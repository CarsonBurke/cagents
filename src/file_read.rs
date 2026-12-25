//! Generic reads in a process that may own SQLite connections. POSIX record
//! locks belong to the process and inode, so closing an unrelated data
//! descriptor for the database or its shared memory can release them. Keep
//! that descriptor in the helper from open through close, even for aliases.

use crate::digest::{DigestWriter, hex};
use crate::{
    descriptor_frame::{FrameByteOrder, receive_json_with_fds_until, send_json_with_fds_until},
    fs_safety::{self, FileRevision, ResolveError, Root},
    terminal::ipc::{read_frame_with_limit, write_frame},
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::Digest as _;
use std::{
    ffi::OsString,
    fs::{File, OpenOptions},
    io::{self, Read, Seek, Write},
    os::{
        fd::{AsFd, OwnedFd},
        unix::{
            fs::{FileExt, MetadataExt, OpenOptionsExt},
            net::UnixStream,
            process::CommandExt,
        },
    },
    path::{Path, PathBuf},
    process::{Child, Command, ExitCode, Stdio},
    time::{Duration, Instant},
};

const HELPER: &str = "--internal-read-file";
const CONTROL_LIMIT: usize = 128 * 1024;
const DESCRIPTOR_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Serialize, Deserialize)]
enum Source {
    #[cfg(target_os = "linux")]
    Pinned,
    #[cfg(target_os = "macos")]
    Literal(OsString),
    Beneath(OsString),
}

#[derive(Clone, Copy, Serialize, Deserialize)]
pub struct FileInfo {
    pub bytes: u64,
    pub regular: bool,
    pub directory: bool,
    /// Which version of the file the descriptor holds.
    pub fingerprint: crate::repository::editor_file::FileFingerprint,
}

#[derive(Serialize, Deserialize)]
enum OpenFailure {
    System(FileError),
    Escaped,
    Beneath {
        message: String,
        not_found: bool,
        already_exists: bool,
        write_refused: bool,
    },
}

#[derive(Serialize, Deserialize)]
struct FileError {
    errno: Option<i32>,
    message: String,
}

impl From<io::Error> for FileError {
    fn from(error: io::Error) -> Self {
        Self {
            errno: error.raw_os_error(),
            message: error.to_string(),
        }
    }
}

impl From<FileError> for io::Error {
    fn from(error: FileError) -> Self {
        error.errno.map_or_else(
            || io::Error::other(error.message),
            io::Error::from_raw_os_error,
        )
    }
}

impl From<io::Error> for OpenFailure {
    fn from(error: io::Error) -> Self {
        Self::System(error.into())
    }
}

impl From<ResolveError> for OpenFailure {
    fn from(error: ResolveError) -> Self {
        match error {
            ResolveError::Escaped { .. } => Self::Escaped,
            ResolveError::Io {
                message,
                not_found,
                already_exists,
                write_refused,
                ..
            } => Self::Beneath {
                message,
                not_found,
                already_exists,
                write_refused,
            },
        }
    }
}

impl OpenFailure {
    fn beneath(self, path: PathBuf) -> ResolveError {
        match self {
            Self::System(error) => ResolveError::io(&path, &error.into()),
            Self::Escaped => ResolveError::Escaped { path },
            Self::Beneath {
                message,
                not_found,
                already_exists,
                write_refused,
            } => ResolveError::Io {
                path,
                message,
                not_found,
                already_exists,
                write_refused,
                // Reading renames nothing.
                no_exclusive_rename: false,
            },
        }
    }
}

#[derive(Serialize, Deserialize)]
enum Request {
    Prefix(u8),
    ReadOnce(u16),
    Read {
        offset: Option<u64>,
        bytes: u64,
        versioned: bool,
    },
    Copy,
    /// [`Request::Copy`] that stops after this many bytes.
    CopyUpTo(u64),
    /// Computes the lowercase SHA-256 hex digest of the opened file, verifying
    /// its version did not change during the read, and keeps the helper alive
    /// for subsequent [`Request::ReadChunk`] calls.
    Digest,
    /// [`Request::Digest`] with the opened file's revision, for a digest a
    /// save is later fenced on: any change since the open refuses it.
    DigestVersioned,
    /// Reads an exact chunk at `offset` (verifying the opened version on both
    /// ends), reports the byte count on `control`, then writes the bytes on
    /// `stdout`, keeping the helper alive for further chunks.
    ReadChunk {
        offset: u64,
        bytes: u32,
    },
}

/// One open file in a child process. Metadata, probes and bytes describe the
/// same descriptor. Dropping a reader stops and reaps the child.
pub struct Reader {
    child: Child,
    control: UnixStream,
    pub info: FileInfo,
}

impl Reader {
    /// Follows symlinks and preserves literal path component semantics.
    pub fn open(path: &Path) -> io::Result<Self> {
        Self::open_literal(path, false)
    }

    /// Opens a path without waiting for a writer if it names a FIFO.
    pub fn open_nonblocking(path: &Path) -> io::Result<Self> {
        Self::open_literal(path, true)
    }

    fn open_literal(path: &Path, nonblocking: bool) -> io::Result<Self> {
        #[cfg(target_os = "linux")]
        let (source, handle) = {
            // Resolve in the caller so magic links such as /proc/self/fd
            // refer to its descriptors. Closing an O_PATH handle skips POSIX
            // lock removal. Only the child reopens it for data access.
            let pinned = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_PATH)
                .open(path)?;
            (Source::Pinned, Some(pinned))
        };
        #[cfg(target_os = "macos")]
        let (source, handle) = (Source::Literal(path.as_os_str().to_owned()), None);
        match Self::start(source, handle, nonblocking) {
            Ok(reader) => Ok(reader),
            Err(OpenFailure::System(error)) => Err(error.into()),
            Err(_) => Err(io::Error::other("invalid file reader response")),
        }
    }

    /// Resolves under the retained directory with the same no-symlink rules
    /// as the in-process resolver, even if the directory has been moved.
    pub fn open_beneath(root: &Root, relative: &Path) -> Result<Self, ResolveError> {
        let path = root.path().join(relative);
        let directory = root
            .retained_directory()
            .map_err(|error| ResolveError::io(&path, &error))?;
        let source = Source::Beneath(relative.as_os_str().to_owned());
        Self::start(source, Some(directory), true).map_err(|error| error.beneath(path))
    }

    fn start(source: Source, handle: Option<File>, nonblocking: bool) -> Result<Self, OpenFailure> {
        let (mut control, worker) = UnixStream::pair()?;
        let mut child = {
            let image = crate::process::own_image()?;
            let mut command = Command::new(image.path());
            command
                .arg(HELPER)
                .stdin(Stdio::from(OwnedFd::from(worker)))
                .stdout(Stdio::piped())
                // Stdin is the control socket and stdout carries bytes. The
                // remaining stdio slot carries the retained root or path handle.
                .stderr(handle.map_or_else(Stdio::null, Stdio::from));
            // SAFETY: this existing hook marks descriptors above stderr
            // close-on-exec without allocating or locking after fork.
            unsafe { command.pre_exec(crate::daemon::seal_inherited_descriptors) };
            command.spawn()?
        };
        // The command's copy of the worker socket is closed now, so a
        // worker that exited before responding gives the caller EOF.
        let info = send(&mut control, &(source, nonblocking)).and_then(|()| receive(&mut control));
        match info {
            Ok(Ok(info)) => Ok(Self {
                child,
                control,
                info,
            }),
            Ok(Err(error)) => {
                stop(&mut child);
                Err(error)
            }
            Err(error) => {
                stop(&mut child);
                Err(error.into())
            }
        }
    }

    /// Reads a small signature and rewinds to the start.
    pub fn prefix(&mut self, bytes: u8) -> io::Result<Vec<u8>> {
        send(&mut self.control, &Request::Prefix(bytes))?;
        receive::<Result<Vec<u8>, FileError>>(&mut self.control)?.map_err(Into::into)
    }

    /// Makes one successful read, preserving a short read on a stream.
    pub fn read_once(mut self, bytes: u16) -> io::Result<Vec<u8>> {
        send(&mut self.control, &Request::ReadOnce(bytes))?;
        receive::<Result<Vec<u8>, FileError>>(&mut self.control)?.map_err(Into::into)
    }

    /// Returns up to `bytes` bytes, with EOF allowed before the limit.
    pub fn read_up_to(self, bytes: u64) -> io::Result<Vec<u8>> {
        self.read_bounded(None, bytes, false)
            .map(|(contents, _)| contents)
    }

    /// Returns up to `bytes` bytes from `offset`, with EOF allowed before the limit.
    pub fn read_at(self, offset: u64, bytes: u64) -> io::Result<Vec<u8>> {
        self.read_bounded(Some(offset), bytes, false)
            .map(|(contents, _)| contents)
    }

    /// Read a bounded snapshot and version from the same descriptor.
    #[cfg(feature = "host")]
    pub(crate) fn read_versioned(self, bytes: u64) -> io::Result<(Vec<u8>, FileRevision)> {
        self.read_at_versioned(0, bytes)
    }

    /// Returns the requested part and the revision of the descriptor that supplied it.
    pub fn read_at_versioned(self, offset: u64, bytes: u64) -> io::Result<(Vec<u8>, FileRevision)> {
        let (contents, revision) =
            self.read_bounded((offset != 0).then_some(offset), bytes, true)?;
        let revision = revision.ok_or_else(|| io::Error::other("missing file revision"))?;
        Ok((contents, revision))
    }

    fn read_bounded(
        mut self,
        offset: Option<u64>,
        bytes: u64,
        versioned: bool,
    ) -> io::Result<(Vec<u8>, Option<FileRevision>)> {
        send(
            &mut self.control,
            &Request::Read {
                offset,
                bytes,
                versioned,
            },
        )?;
        let output = self.child.stdout.take().expect("piped file reader output");
        let mut contents = Vec::new();
        output.take(bytes).read_to_end(&mut contents)?;
        let (read, revision) =
            receive::<Result<(u64, Option<FileRevision>), FileError>>(&mut self.control)??;
        if contents.len() as u64 != read {
            return Err(io::Error::other(
                "the file reader returned an incomplete read",
            ));
        }
        Ok((contents, revision))
    }

    /// Copies directly into an already-open destination so kernel-assisted
    /// file-to-file copies remain available.
    pub fn copy_to(self, target: &File) -> io::Result<u64> {
        self.copy_with(target, Request::Copy)
    }

    /// [`Self::copy_to`] that copies at most `bytes` bytes, so a file that
    /// grows while it is copied can't fill the destination's disk. A copy
    /// that returns `bytes` may have stopped short of the file's end.
    pub fn copy_up_to(self, target: &File, bytes: u64) -> io::Result<u64> {
        self.copy_with(target, Request::CopyUpTo(bytes))
    }

    /// Computes the lowercase SHA-256 digest of the opened descriptor from
    /// start to finish, failing with [`io::ErrorKind::WouldBlock`] if the
    /// underlying inode is modified in place during the read. Keeps the reader
    /// open for subsequent [`Self::read_chunk`] calls.
    pub fn digest(&mut self) -> io::Result<String> {
        send(&mut self.control, &Request::Digest)?;
        receive::<Result<String, FileError>>(&mut self.control)?.map_err(Into::into)
    }

    /// Computes the opened file's digest as [`Self::digest`] does, with the
    /// revision it was read at.
    #[cfg(feature = "host")]
    pub(crate) fn digest_versioned(&mut self) -> io::Result<(String, FileRevision)> {
        send(&mut self.control, &Request::DigestVersioned)?;
        receive::<Result<(String, FileRevision), FileError>>(&mut self.control)?.map_err(Into::into)
    }

    /// Reads exactly `bytes` starting at `offset` from the opened descriptor,
    /// failing with [`io::ErrorKind::WouldBlock`] if the underlying inode was
    /// modified in place since open. Keeps the reader open for further chunks.
    pub fn read_chunk(&mut self, offset: u64, bytes: u32) -> io::Result<Vec<u8>> {
        send(&mut self.control, &Request::ReadChunk { offset, bytes })?;
        let length = receive::<Result<u32, FileError>>(&mut self.control)??;
        if length != bytes {
            return Err(io::Error::other(
                "the file reader returned an unexpected chunk size",
            ));
        }
        let mut contents = vec![0; length as usize];
        if length > 0 {
            let output = self
                .child
                .stdout
                .as_mut()
                .ok_or_else(|| io::Error::other("missing piped file reader output"))?;
            output.read_exact(&mut contents)?;
        }
        Ok(contents)
    }

    fn copy_with(mut self, target: &File, request: Request) -> io::Result<u64> {
        send(&mut self.control, &request)?;
        send_json_with_fds_until(
            &self.control,
            &(),
            &[target.as_fd()],
            Instant::now() + DESCRIPTOR_TIMEOUT,
            CONTROL_LIMIT,
            1,
            FrameByteOrder::LittleEndian,
        )
        .map_err(io::Error::other)?;
        receive::<Result<u64, FileError>>(&mut self.control)?.map_err(Into::into)
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        stop(&mut self.child);
    }
}

fn stop(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

fn send(control: &mut UnixStream, value: &impl Serialize) -> io::Result<()> {
    write_frame(control, value).map_err(io::Error::other)
}

fn next<T: DeserializeOwned>(control: &mut UnixStream) -> io::Result<Option<T>> {
    read_frame_with_limit(control, CONTROL_LIMIT).map_err(io::Error::other)
}

fn receive<T: DeserializeOwned>(control: &mut UnixStream) -> io::Result<T> {
    next(control)?.ok_or_else(|| io::Error::other("the file reader exited early"))
}

/// Dispatch before opening app state or taking a window or daemon lease.
/// On Darwin also pin the running image for readers started after an update.
#[doc(hidden)]
pub fn hook() -> Option<ExitCode> {
    if std::env::args_os()
        .nth(1)
        .is_some_and(|argument| argument == HELPER)
    {
        return Some(if serve().is_ok() {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        });
    }
    #[cfg(target_os = "macos")]
    let _ = crate::process::pin_own_image();
    None
}

fn serve() -> io::Result<()> {
    let mut control = UnixStream::from(io::stdin().as_fd().try_clone_to_owned()?);
    let (source, nonblocking) = receive::<(Source, bool)>(&mut control)?;
    let opened = open_source(source, nonblocking).and_then(|file| {
        let metadata = file.metadata()?;
        Ok((
            file,
            FileRevision::from_metadata(&metadata),
            content_identity(&metadata),
            FileInfo {
                bytes: metadata.len(),
                regular: metadata.is_file(),
                directory: metadata.is_dir(),
                fingerprint: crate::repository::editor_file::FileFingerprint::of(&metadata),
            },
        ))
    });
    let (mut file, opened_revision, opened_content, info) = match opened {
        Ok(opened) => opened,
        Err(error) => return send(&mut control, &Err::<FileInfo, _>(error)),
    };
    send(&mut control, &Ok::<_, OpenFailure>(info))?;
    // A versioned range uses the length and fingerprint sent at open. Refuse
    // changes between that observation and either end of the read.
    let check_opened_version = |file: &File| -> io::Result<()> {
        let metadata = file.metadata()?;
        if FileRevision::from_metadata(&metadata) != opened_revision
            || crate::repository::editor_file::FileFingerprint::of(&metadata) != info.fingerprint
        {
            return Err(io::Error::from_raw_os_error(libc::EAGAIN));
        }
        Ok(())
    };
    // Streaming digest/chunk reads check inode content stability without
    // `st_ctime`: unlinking or atomically replacing a file updates `st_ctime`
    // (decrementing `st_nlink`) without changing the opened inode's bytes.
    let check_content_unchanged = |file: &File| -> io::Result<()> {
        let metadata = file.metadata()?;
        if content_identity(&metadata) != opened_content {
            return Err(io::Error::from_raw_os_error(libc::EAGAIN));
        }
        Ok(())
    };
    while let Some(request) = next(&mut control)? {
        match request {
            Request::Prefix(bytes) => {
                let result = probe(&mut file, bytes).map_err(FileError::from);
                send(&mut control, &result)?;
            }
            Request::ReadOnce(bytes) => {
                let result = read_once(&mut file, bytes).map_err(FileError::from);
                return send(&mut control, &result);
            }
            Request::Read {
                offset,
                bytes,
                versioned,
            } => {
                // Finish writing stdout before reporting the byte count. The
                // parent drains it up to the limit or until we exit.
                let mut output = File::from(io::stdout().as_fd().try_clone_to_owned()?);
                let result = (|| -> io::Result<_> {
                    if versioned {
                        check_opened_version(&file)?;
                    }
                    if let Some(offset) = offset {
                        file.seek(io::SeekFrom::Start(offset))?;
                    }
                    let read = io::copy(&mut (&mut file).take(bytes), &mut output)?;
                    if versioned {
                        check_opened_version(&file)?;
                    }
                    Ok((read, versioned.then_some(opened_revision)))
                })()
                .map_err(FileError::from);
                return send(&mut control, &result);
            }
            Request::Digest => {
                let result = digest_versioned(&mut file, info.bytes, &check_content_unchanged)
                    .map_err(FileError::from);
                send(&mut control, &result)?;
            }
            Request::DigestVersioned => {
                let result = digest_versioned(&mut file, info.bytes, &check_opened_version)
                    .map(|digest| (digest, opened_revision))
                    .map_err(FileError::from);
                send(&mut control, &result)?;
            }
            Request::ReadChunk { offset, bytes } => {
                let result = read_chunk_versioned(
                    &file,
                    offset,
                    bytes,
                    info.bytes,
                    &check_content_unchanged,
                );
                match result {
                    Ok(chunk) => {
                        // Report the byte count on `control` before streaming
                        // the payload on `stdout` so multi-megabyte chunks
                        // never deadlock against the OS pipe buffer.
                        send(&mut control, &Ok::<u32, FileError>(bytes))?;
                        if !chunk.is_empty() {
                            let mut output = File::from(io::stdout().as_fd().try_clone_to_owned()?);
                            output.write_all(&chunk)?;
                        }
                    }
                    Err(error) => {
                        send(&mut control, &Err::<u32, FileError>(error.into()))?;
                    }
                }
            }
            request @ (Request::Copy | Request::CopyUpTo(_)) => {
                let ((), targets) = receive_json_with_fds_until(
                    &control,
                    Instant::now() + DESCRIPTOR_TIMEOUT,
                    CONTROL_LIMIT,
                    1,
                    FrameByteOrder::LittleEndian,
                )
                .map_err(io::Error::other)?;
                let [target] = <[_; 1]>::try_from(targets)
                    .map_err(|_| io::Error::other("the file reader needs one copy destination"))?;
                let mut target = File::from(target);
                let result = match request {
                    Request::CopyUpTo(bytes) => io::copy(&mut file.take(bytes), &mut target),
                    _ => io::copy(&mut file, &mut target),
                }
                .map_err(FileError::from);
                return send(&mut control, &result);
            }
        }
    }
    Ok(())
}

fn open_source(source: Source, nonblocking: bool) -> Result<File, OpenFailure> {
    let path = match source {
        #[cfg(target_os = "linux")]
        Source::Pinned => crate::descriptor::inherited_file_path(libc::STDERR_FILENO),
        #[cfg(target_os = "macos")]
        Source::Literal(path) => PathBuf::from(path),
        Source::Beneath(path) => {
            let directory = io::stderr().as_fd().try_clone_to_owned()?;
            let root = Root::from_inherited_directory(directory);
            return fs_safety::open_beneath(&root, Path::new(&path)).map_err(Into::into);
        }
    };
    OpenOptions::new()
        .read(true)
        .custom_flags(if nonblocking { libc::O_NONBLOCK } else { 0 })
        .open(path)
        .map_err(Into::into)
}

fn read_once(file: &mut File, bytes: u16) -> io::Result<Vec<u8>> {
    let mut buffer = vec![0; usize::from(bytes)];
    let count = loop {
        match file.read(&mut buffer) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            result => break result?,
        }
    };
    buffer.truncate(count);
    Ok(buffer)
}

fn probe(file: &mut File, bytes: u8) -> io::Result<Vec<u8>> {
    let mut prefix = Vec::new();
    file.take(u64::from(bytes)).read_to_end(&mut prefix)?;
    file.rewind()?;
    Ok(prefix)
}

fn digest_versioned(
    file: &mut File,
    expected_bytes: u64,
    check_opened_version: &impl Fn(&File) -> io::Result<()>,
) -> io::Result<String> {
    check_opened_version(file)?;
    file.rewind()?;
    // One byte past the expected length shows the file grew while it was read.
    let mut hasher = DigestWriter(sha2::Sha256::new());
    let limit = expected_bytes.saturating_add(1);
    if io::copy(&mut (&mut *file).take(limit), &mut hasher)? != expected_bytes {
        return Err(io::Error::from_raw_os_error(libc::EAGAIN));
    }
    check_opened_version(file)?;
    file.rewind()?;
    Ok(hex(&hasher.0.finalize()))
}

fn content_identity(metadata: &std::fs::Metadata) -> (u64, u64, u64, i64, i64) {
    (
        metadata.dev(),
        metadata.ino(),
        metadata.len(),
        metadata.mtime(),
        metadata.mtime_nsec(),
    )
}

fn read_chunk_versioned(
    file: &File,
    offset: u64,
    bytes: u32,
    expected_bytes: u64,
    check_opened_version: &impl Fn(&File) -> io::Result<()>,
) -> io::Result<Vec<u8>> {
    check_opened_version(file)?;
    let Some(end) = offset.checked_add(u64::from(bytes)) else {
        return Err(io::Error::from_raw_os_error(libc::EAGAIN));
    };
    if end > expected_bytes {
        return Err(io::Error::from_raw_os_error(libc::EAGAIN));
    }
    let mut buffer = vec![0u8; bytes as usize];
    if bytes > 0 {
        file.read_exact_at(&mut buffer, offset).map_err(|error| {
            if error.kind() == io::ErrorKind::UnexpectedEof {
                io::Error::from_raw_os_error(libc::EAGAIN)
            } else {
                error
            }
        })?;
    }
    check_opened_version(file)?;
    Ok(buffer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::digest::sha256_hex;
    use std::{
        fs,
        os::unix::{ffi::OsStringExt, fs::symlink},
    };

    #[test]
    fn reads_a_pinned_worktree_and_preserves_literal_names() {
        let directory = tempfile::tempdir().unwrap();
        let original = directory.path().join("original");
        fs::create_dir(&original).unwrap();
        let relative = PathBuf::from(OsString::from_vec(b"file-\xff".to_vec()));
        fs::write(original.join(&relative), b"retained").unwrap();
        symlink(&relative, original.join("alias")).unwrap();
        let root = Root::open_local(&original).unwrap();
        let moved = directory.path().join("moved");
        fs::rename(&original, &moved).unwrap();
        fs::create_dir(&original).unwrap();
        fs::write(original.join(&relative), b"replacement").unwrap();

        assert!(matches!(
            Reader::open_beneath(&root, Path::new("alias")),
            Err(ResolveError::Escaped { .. })
        ));
        assert!(matches!(
            Reader::open_beneath(&root, Path::new("../original")),
            Err(ResolveError::Escaped { .. })
        ));
        let mut file = Reader::open_beneath(&root, &relative).unwrap();
        assert_eq!(file.prefix(3).unwrap(), b"ret");
        assert_eq!(file.read_up_to(100).unwrap(), b"retained");
        assert_eq!(
            Reader::open(&moved.join("alias"))
                .unwrap()
                .read_up_to(100)
                .unwrap(),
            b"retained",
        );
    }

    #[test]
    fn a_bounded_copy_stops_at_its_limit_when_the_file_grows_after_open() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("growing");
        fs::write(&path, b"a").unwrap();
        let file = Reader::open(&path).unwrap();
        fs::write(&path, b"abcdef").unwrap();
        let target = tempfile::tempfile_in(directory.path()).unwrap();
        assert_eq!(file.copy_up_to(&target, 4).unwrap(), 4);
        let mut copied = Vec::new();
        (&target).rewind().unwrap();
        (&target).read_to_end(&mut copied).unwrap();
        assert_eq!(copied, b"abcd");
    }

    #[test]
    fn limits_bytes_when_the_file_grows_after_open() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("growing");
        fs::write(&path, b"a").unwrap();
        let file = Reader::open(&path).unwrap();
        assert_eq!(file.info.bytes, 1);
        fs::write(&path, b"abcdef").unwrap();
        assert_eq!(file.read_up_to(3).unwrap(), b"abc");
    }

    #[test]
    fn a_versioned_range_requires_the_metadata_reported_at_open() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("versioned");
        fs::write(&path, b"old").unwrap();
        let file = Reader::open(&path).unwrap();
        assert_eq!(file.info.bytes, 3);
        fs::write(&path, b"new contents").unwrap();
        let error = file.read_at_versioned(0, 3).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::WouldBlock);

        let file = Reader::open(&path).unwrap();
        let (bytes, revision) = file.read_at_versioned(4, 8).unwrap();
        assert_eq!(bytes, b"contents");
        assert_eq!(
            revision,
            FileRevision::of(&File::open(&path).unwrap()).unwrap()
        );
    }

    #[test]
    fn reads_a_range_and_names_the_version_it_opened() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("range");
        fs::write(&path, b"abcdef").unwrap();
        let file = Reader::open(&path).unwrap();
        assert_eq!(
            file.info.fingerprint,
            crate::repository::editor_file::FileFingerprint::of(&fs::metadata(&path).unwrap())
        );
        assert_eq!(file.read_at(2, 3).unwrap(), b"cde");
        assert_eq!(Reader::open(&path).unwrap().read_at(4, 10).unwrap(), b"ef");
        assert_eq!(Reader::open(&path).unwrap().read_at(9, 10).unwrap(), b"");
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn generic_reads_keep_sqlite_database_and_shared_memory_locks() {
        use std::{os::fd::AsRawFd, process::Command};

        const VISITOR: &str = "CAGENTS_FILE_READ_LOCK_VISITOR";
        const TEST: &str =
            "file_read::tests::generic_reads_keep_sqlite_database_and_shared_memory_locks";
        const DB: &str = "live.sqlite3";
        const SHM: &str = "live.sqlite3-shm";

        if let Some(directory) = std::env::var_os(VISITOR) {
            for name in [DB, SHM] {
                let file = File::open(Path::new(&directory).join(name)).unwrap();
                // SAFETY: flock is an integer-field struct, and zero length
                // asks about every byte from l_start through the end.
                let mut lock: libc::flock = unsafe { std::mem::zeroed() };
                lock.l_type = libc::F_WRLCK as libc::c_short;
                lock.l_whence = libc::SEEK_SET as libc::c_short;
                // SAFETY: both the descriptor and flock are valid for F_GETLK.
                let result = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETLK, &mut lock) };
                assert_eq!(result, 0, "{}", io::Error::last_os_error());
                assert_ne!(i32::from(lock.l_type), libc::F_UNLCK, "{name}");
                // SAFETY: getppid has no preconditions.
                assert_eq!(lock.l_pid, unsafe { libc::getppid() }, "{name}");
            }
            println!("SQLite locks verified");
            return;
        }

        let directory = tempfile::tempdir().unwrap();
        let db = directory.path().join(DB);
        let writer = rusqlite::Connection::open(&db).unwrap();
        writer
            .execute_batch(
                "PRAGMA journal_mode = WAL;
                 CREATE TABLE item (name TEXT);
                 BEGIN IMMEDIATE;
                 INSERT INTO item VALUES ('held');",
            )
            .unwrap();
        fs::hard_link(&db, directory.path().join("db-alias")).unwrap();
        fs::hard_link(
            directory.path().join(SHM),
            directory.path().join("shm-alias"),
        )
        .unwrap();
        let root = Root::open_local(directory.path()).unwrap();
        let verify_locks = || {
            let output = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", TEST, "--nocapture"])
                .env(VISITOR, directory.path())
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success() && stdout.contains("SQLite locks verified"),
                "{stdout}\n{}",
                String::from_utf8_lossy(&output.stderr),
            );
        };

        verify_locks();
        for name in [DB, SHM, "db-alias", "shm-alias"] {
            let file = Reader::open(&directory.path().join(name)).unwrap();
            assert!(file.info.regular);
            drop(file);
            verify_locks();

            let mut file = Reader::open_beneath(&root, Path::new(name)).unwrap();
            let prefix = file.prefix(16).unwrap();
            let bytes = file.read_up_to(32).unwrap();
            assert_eq!(prefix, bytes[..16]);
            verify_locks();

            let file = Reader::open(&directory.path().join(name)).unwrap();
            let copy_path = directory.path().join("copy");
            let target = File::create(&copy_path).unwrap();
            let copied = file.copy_to(&target).unwrap();
            let copy = fs::read(&copy_path).unwrap();
            assert_eq!(copied, copy.len() as u64);
            assert!(copy.starts_with(&bytes));
            verify_locks();

            let mut file = Reader::open(&directory.path().join(name)).unwrap();
            let digest = file.digest().unwrap();
            assert_eq!(digest, sha256_hex(&copy));
            let chunk = file.read_chunk(0, copy.len().min(64) as u32).unwrap();
            assert_eq!(chunk, copy[..chunk.len()]);
            drop(file);
            verify_locks();
        }
        writer.execute_batch("ROLLBACK").unwrap();
    }

    #[test]
    fn streams_multi_megabyte_file_via_digest_and_chunks() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("large.bin");
        let chunk_size = 1024 * 1024u32;
        let payload: Vec<u8> = (0..(chunk_size as usize * 2 + 123))
            .map(|n| ((n * 31) % 251) as u8)
            .collect();
        fs::write(&path, &payload).unwrap();

        let mut reader = Reader::open_nonblocking(&path).unwrap();
        assert_eq!(reader.info.bytes, payload.len() as u64);
        let expected_digest = sha256_hex(&payload);
        assert_eq!(reader.digest().unwrap(), expected_digest);

        let mut reassembled = Vec::with_capacity(payload.len());
        let mut offset = 0u64;
        while offset < reader.info.bytes {
            let want = (reader.info.bytes - offset).min(u64::from(chunk_size)) as u32;
            let part = reader.read_chunk(offset, want).unwrap();
            assert_eq!(part.len(), want as usize);
            reassembled.extend_from_slice(&part);
            offset += u64::from(want);
        }
        assert_eq!(reassembled, payload);
    }

    #[test]
    fn streaming_survives_atomic_replacement_and_refuses_in_place_mutation() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("atomic.bin");
        let original = b"original-contents-before-rename";
        fs::write(&path, original).unwrap();

        let mut reader = Reader::open_nonblocking(&path).unwrap();
        let expected = sha256_hex(original);
        assert_eq!(reader.digest().unwrap(), expected);

        // Atomic replacement swaps the directory entry to a new inode and
        // updates `st_ctime` on the unlinked inode; the held descriptor keeps
        // reading the original file intact.
        std::thread::sleep(Duration::from_millis(20));
        let replacement = directory.path().join("replacement.tmp");
        fs::write(&replacement, b"replaced").unwrap();
        fs::rename(&replacement, &path).unwrap();
        assert_eq!(
            reader.read_chunk(0, original.len() as u32).unwrap(),
            original
        );

        // In-place overwrite mutates the same inode and must fail with
        // WouldBlock rather than serving mismatched bytes.
        let mut live = Reader::open_nonblocking(&path).unwrap();
        assert_eq!(live.info.bytes, 8);
        assert_eq!(live.digest().unwrap(), sha256_hex(b"replaced"));
        fs::write(&path, b"mutated-in-place").unwrap();
        let error = live.read_chunk(0, 8).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
    }
}
