//! Private state-file I/O, worker lock handling, bounded command execution, and release digest verification.

use super::*;
use crate::digest::DigestWriter;

pub(super) fn private_create(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
}
pub(super) fn read_private(path: &Path, limit: u64) -> Result<Vec<u8>, UpdateError> {
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file()
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.mode() & 0o077 != 0
        || metadata.len() > limit
    {
        return Err(invalid("unsafe updater state file"));
    }
    let mut bytes = Vec::new();
    (&mut file).take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(invalid("updater state exceeds limit"));
    }
    Ok(bytes)
}
pub(super) fn read_job(state: &Path) -> Result<Option<UpdateJob>, UpdateError> {
    match read_private(&state.join("status.json"), JOB_STATE_LIMIT) {
        Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
        Err(UpdateError::Io(error)) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

pub(super) fn write_job(state: &Path, job: &UpdateJob) -> Result<(), UpdateError> {
    write_state_file(state, "status.json", job)
}

/// With the worker lease held, publish the replacement before retiring the
/// optional details for the previous job.
pub(super) fn write_new_job(state: &Path, job: &UpdateJob) -> Result<(), UpdateError> {
    write_job(state, job)?;
    if let Err(error) = resume_census::clear(state) {
        tracing::warn!(%error, "could not clear superseded update resume data");
    }
    Ok(())
}

pub(super) fn write_state_file(
    state: &Path,
    name: &str,
    value: &impl Serialize,
) -> Result<(), UpdateError> {
    write_state_file_through(state, name, &temporary_state_file(state), value)
}

fn temporary_state_file(state: &Path) -> PathBuf {
    state.join(format!("status-{}.tmp", uuid::Uuid::new_v4()))
}

pub(super) fn write_state_file_through(
    state: &Path,
    name: &str,
    temporary: &Path,
    value: &impl Serialize,
) -> Result<(), UpdateError> {
    let mut bytes = serde_json::to_vec(value)?;
    bytes.push(b'\n');
    replace_state_file(state, name, temporary, &bytes)
}

/// Replaces `name` with exactly `bytes`, for a file whose digest is recorded.
pub(super) fn write_state_bytes(state: &Path, name: &str, bytes: &[u8]) -> Result<(), UpdateError> {
    replace_state_file(state, name, &temporary_state_file(state), bytes)
}

fn replace_state_file(
    state: &Path,
    name: &str,
    temporary: &Path,
    bytes: &[u8],
) -> Result<(), UpdateError> {
    let mut file = private_create(temporary)?;
    let result = (|| {
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::rename(temporary, state.join(name))?;
        File::open(state)?.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(temporary);
    }
    result
}
pub(super) fn acquire_lock(state: &Path) -> Result<crate::instance::OwnedLock, UpdateError> {
    lock_file(open_worker_lock(state)?)
}

pub(super) fn open_worker_lock(state: &Path) -> Result<File, UpdateError> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(state.join("lock"))?;
    validate_lock(&file)?;
    Ok(file)
}

pub(super) fn lock_file(file: File) -> Result<crate::instance::OwnedLock, UpdateError> {
    crate::instance::owned_file_lock(file, libc::LOCK_EX | libc::LOCK_NB).map_err(|error| {
        if error.kind() == io::ErrorKind::WouldBlock {
            UpdateError::Busy
        } else {
            error.into()
        }
    })
}

pub(super) fn validate_lock(file: &File) -> Result<(), UpdateError> {
    let metadata = file.metadata()?;
    if !metadata.is_file()
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.mode() & 0o077 != 0
        || metadata.nlink() != 1
    {
        return Err(invalid("unsafe updater lock"));
    }
    Ok(())
}
pub(super) fn inherited_lock(state: &Path) -> Result<File, UpdateError> {
    // SAFETY: F_GETFD probes existence before taking ownership of the reserved fd.
    if unsafe { libc::fcntl(WORKER_LOCK_FD, libc::F_GETFD) } == -1 {
        return Err(invalid(
            "update-worker must be started by the Update action",
        ));
    }
    let file = unsafe { File::from_raw_fd(WORKER_LOCK_FD) };
    validate_lock(&file)?;
    let actual = file.metadata()?;
    let expected = fs::symlink_metadata(state.join("lock"))?;
    if actual.dev() != expected.dev() || actual.ino() != expected.ino() {
        return Err(invalid("worker inherited the wrong lock"));
    }
    let lock = lock_file(file)?;
    if unsafe { libc::fcntl(lock.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) } == -1 {
        return Err(io::Error::last_os_error().into());
    }
    // The successor may inherit this same description with the acknowledged
    // checkpoint. The worker must close its copy without issuing LOCK_UN.
    Ok(lock.into_file())
}

/// A bounded command's JSON reply. `serde_json::from_reader` would take the
/// file one byte per `read(2)`, and would compile every type in the reply again
/// for a reader nothing else uses; a stopped session's record is most of them.
pub(super) fn read_json<T: serde::de::DeserializeOwned>(
    mut output: File,
) -> Result<T, UpdateError> {
    let mut bytes = Vec::new();
    output.read_to_end(&mut bytes)?;
    Ok(serde_json::from_slice(&bytes)?)
}

/// Stream a subprocess into sealed storage without buffering a release binary
/// in memory. Extraction and candidate probes share the downloader's limits.
pub(super) fn bounded_command(
    command: &mut Command,
    operation: &'static str,
    limit: u64,
    timeout: Duration,
    cancellation: &CancellationToken,
) -> Result<File, UpdateError> {
    bounded_command_with_stderr(
        command,
        operation,
        limit,
        timeout,
        cancellation,
        Stdio::null(),
    )
}

pub(super) fn bounded_command_with_stderr(
    command: &mut Command,
    operation: &'static str,
    limit: u64,
    timeout: Duration,
    cancellation: &CancellationToken,
    stderr: Stdio,
) -> Result<File, UpdateError> {
    let file = anonymous_file()?;
    bounded_command_into(
        command,
        operation,
        limit,
        timeout,
        cancellation,
        stderr,
        file,
    )
}

/// As [`bounded_command_with_stderr`], adding at most `limit` bytes to `file`,
/// which `anonymous_file` made. A caller that keeps a duplicate of it still
/// has what arrived when this fails.
pub(super) fn bounded_command_into(
    command: &mut Command,
    operation: &'static str,
    limit: u64,
    timeout: Duration,
    cancellation: &CancellationToken,
    stderr: Stdio,
    mut file: File,
) -> Result<File, UpdateError> {
    if cancellation.cancelled() {
        return Err(UpdateError::Cancelled);
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(stderr)
        .process_group(0);
    let child = command
        .spawn()
        .map_err(|error| invalid(format!("cannot start {operation}: {error}")))?;
    let mut child = StreamingChild::new(child)?;
    let mut pipe = child.child.stdout.take().expect("piped stdout");
    let result = (|| {
        let fd = pipe.as_raw_fd();
        // SAFETY: flags are changed on the live stdout descriptor only.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if flags == -1 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } == -1
        {
            return Err(io::Error::last_os_error().into());
        }
        let start = Instant::now();
        let mut total = 0u64;
        let mut buffer = [0u8; 64 * 1024];
        loop {
            if cancellation.cancelled() {
                return Err(UpdateError::Cancelled);
            }
            if start.elapsed() > timeout {
                return Err(UpdateError::Timeout(operation));
            }
            match pipe.read(&mut buffer) {
                Ok(0) => (),
                Ok(length) => {
                    total += length as u64;
                    if total > limit {
                        return Err(invalid(format!("{operation} exceeds its size limit")));
                    }
                    file.write_all(&buffer[..length])?;
                    continue;
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    let mut watched = libc::pollfd {
                        fd,
                        events: libc::POLLIN,
                        revents: 0,
                    };
                    // SAFETY: the pipe owns fd and watched holds one pollfd.
                    // Recheck cancellation and the deadline after a bounded wait.
                    if unsafe { libc::poll(&mut watched, 1, 20) } < 0 {
                        let error = io::Error::last_os_error();
                        if error.kind() != io::ErrorKind::Interrupted {
                            return Err(error.into());
                        }
                    }
                    continue;
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error.into()),
            }
            if let Some(status) = child.observed_exit_status()? {
                if !status.success() {
                    return Err(UpdateError::Exited { operation, status });
                }
                break;
            }
            // Stdout reached EOF, but the child may still be running. A
            // readability wait on a hung-up pipe would wake immediately.
            thread::sleep(Duration::from_millis(20));
        }
        let mut file = seal_file(file)?;
        file.seek(SeekFrom::Start(0))?;
        Ok(file)
    })();
    // Keep the original leader unreaped through failed status and sealing/seek
    // errors, since each still needs original-group cleanup. Success preserves
    // the existing policy of leaving independently running descendants alone.
    let cleanup = child.finish(result.is_err());
    match (result, cleanup) {
        (Err(operation), Err(cleanup)) => Err(UpdateError::Cleanup {
            operation: Box::new(operation),
            cleanup,
        }),
        (Err(operation), Ok(())) => Err(operation),
        (Ok(_), Err(cleanup)) => Err(cleanup.into()),
        (Ok(file), Ok(())) => Ok(file),
    }
}

/// Sole owner of the streaming command. No observation releases its leader
/// until every operation that can still fail and require group cleanup ends.
pub(super) struct StreamingChild {
    pub(super) child: std::process::Child,
    pub(super) identity: OwnedFd,
    pub(super) finished: bool,
}

impl StreamingChild {
    pub(super) fn new(child: std::process::Child) -> io::Result<Self> {
        // Capture before the freshly spawned child can be reaped or handed off.
        let identity = crate::process::identity::child_identity(&child);
        Self::with_identity(child, identity)
    }

    pub(super) fn with_identity(
        mut child: std::process::Child,
        identity: io::Result<OwnedFd>,
    ) -> io::Result<Self> {
        let identity = match identity {
            Ok(identity) => identity,
            Err(error) => {
                // Capture failed before any reaping/handoff. The fresh leader
                // still reserves its original group; no lifecycle fallback follows.
                let group = if unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) } == 0 {
                    Ok(())
                } else {
                    let error = io::Error::last_os_error();
                    if error.raw_os_error() == Some(libc::ESRCH) {
                        Ok(())
                    } else {
                        Err(error)
                    }
                };
                // Never synchronously wait on a known-live, signal-denied child.
                let cleanup = child
                    .kill()
                    .and_then(|()| child.wait().map(|_| ()))
                    .and(group);
                return Err(match cleanup {
                    Ok(()) => error,
                    Err(cleanup) => io::Error::new(
                        error.kind(),
                        format!("{error}; streaming startup cleanup is unconfirmed: {cleanup}"),
                    ),
                });
            }
        };
        Ok(Self {
            child,
            identity,
            finished: false,
        })
    }

    /// Only finish omits WNOWAIT, after its last possible group signal.
    pub(super) fn status(&self, flags: i32) -> io::Result<Option<std::process::ExitStatus>> {
        crate::process::identity::child_exit_status(&self.identity, self.child.id(), flags)
    }

    pub(super) fn observed_exit_status(&self) -> io::Result<Option<std::process::ExitStatus>> {
        self.status(libc::WEXITED | libc::WNOHANG | libc::WNOWAIT)
    }

    pub(super) fn finish(&mut self, terminate_group: bool) -> io::Result<()> {
        self.finish_with(terminate_group, |group| {
            // SAFETY: the sole owner retains its original leader until final reap.
            if unsafe { libc::kill(-(group as i32), libc::SIGKILL) } == 0 {
                Ok(())
            } else {
                let error = io::Error::last_os_error();
                if error.raw_os_error() == Some(libc::ESRCH) {
                    Ok(())
                } else {
                    Err(error)
                }
            }
        })
    }

    pub(super) fn finish_with(
        &mut self,
        terminate_group: bool,
        signal: impl FnOnce(u32) -> io::Result<()>,
    ) -> io::Result<()> {
        if self.finished {
            return Ok(());
        }
        // Ownership loss is final; Drop cannot retry a numeric signal later.
        self.finished = true;
        let observed = self.observed_exit_status()?;
        let cleanup = if terminate_group {
            signal(self.child.id())
        } else {
            Ok(())
        };
        // Darwin refuses to signal a group whose only member is an exited
        // leader awaiting its reap, as this one is: nothing is left to kill.
        #[cfg(target_os = "macos")]
        let cleanup = match cleanup {
            Err(error) if observed.is_some() && error.raw_os_error() == Some(libc::EPERM) => Ok(()),
            cleanup => cleanup,
        };
        // A failed signal must not leave a known-exited original leader as a
        // zombie. Conversely, a known-live signal-denied child cannot be waited
        // on indefinitely just to report cleanup uncertainty.
        if cleanup.is_ok() || observed.is_some() {
            let reap = self.status(libc::WEXITED).and_then(|status| {
                status.ok_or_else(|| {
                    io::Error::other("streaming child final reap returned no status")
                })
            });
            if let Err(reap) = reap {
                return Err(match cleanup {
                    Err(cleanup) => io::Error::new(
                        cleanup.kind(),
                        format!("{cleanup}; final reap also failed: {reap}"),
                    ),
                    Ok(()) => reap,
                });
            }
        }
        cleanup
    }
}

impl Drop for StreamingChild {
    fn drop(&mut self) {
        let _ = self.finish(true);
    }
}

#[cfg(target_os = "linux")]
pub(super) fn anonymous_file() -> io::Result<File> {
    let name = std::ffi::CString::new("cagents-verified-update").expect("literal has no nul");
    let fd =
        unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING) };
    if fd == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { File::from_raw_fd(fd) })
}
/// Darwin has no memfd: an unlinked file in the per-user temporary
/// directory, which no other process can name. Its descriptor closes on exec.
#[cfg(target_os = "macos")]
pub(super) fn anonymous_file() -> io::Result<File> {
    tempfile::tempfile()
}
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(super) fn anonymous_file() -> io::Result<File> {
    Err(io::Error::other("self-update requires Linux or macOS"))
}
/// The file `anonymous_file` made, its bytes fixed from here on: every later
/// write, truncation or resize through the returned file fails.
#[cfg(target_os = "linux")]
pub(super) fn seal_file(file: File) -> io::Result<File> {
    let seals = libc::F_SEAL_WRITE | libc::F_SEAL_GROW | libc::F_SEAL_SHRINK | libc::F_SEAL_SEAL;
    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_ADD_SEALS, seals) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(file)
}
/// Darwin has no seals, and no file flag refuses writes through a descriptor
/// already open for them. Sealing instead returns a read-only descriptor of
/// a clone of the bytes written so far, so every later write or truncation
/// through it fails, as on a sealed memfd. On APFS the clone shares the
/// file's blocks; elsewhere the bytes are copied. The clone is unlinked at
/// once and lives only as long as the returned file.
#[cfg(target_os = "macos")]
pub(super) fn seal_file(file: File) -> io::Result<File> {
    use std::os::unix::fs::FileExt;
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("sealed");
    let parent = File::open(directory.path())?;
    // SAFETY: both descriptors are open for the call and the name is
    // NUL-terminated. The clone is created anew, never followed.
    let cloned =
        unsafe { libc::fclonefileat(file.as_raw_fd(), parent.as_raw_fd(), c"sealed".as_ptr(), 0) };
    if cloned == -1 {
        let error = io::Error::last_os_error();
        if !matches!(
            error.raw_os_error(),
            Some(libc::ENOTSUP | libc::EOPNOTSUPP | libc::EXDEV)
        ) {
            return Err(error);
        }
        let mut copy = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_CLOEXEC)
            .open(&path)?;
        let mut buffer = vec![0_u8; 1 << 20];
        let mut offset = 0;
        loop {
            match file.read_at(&mut buffer, offset) {
                Ok(0) => break,
                Ok(read) => {
                    copy.write_all(&buffer[..read])?;
                    offset += read as u64;
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
    }
    // Opened close-on-exec, as the writable file was.
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_CLOEXEC)
        .open(&path)
}
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(super) fn seal_file(_: File) -> io::Result<File> {
    Err(io::Error::other("self-update requires Linux or macOS"))
}

pub(super) fn checksum_for(manifest: &str, name: &str) -> Result<[u8; 32], UpdateError> {
    let mut found = None;
    for line in manifest.lines() {
        let bytes = line.as_bytes();
        if bytes.len() < 67 || bytes[64] != b' ' || !matches!(bytes[65], b' ' | b'*') {
            return Err(invalid("malformed release checksum manifest"));
        }
        if &line[66..] != name {
            continue;
        }
        if found.is_some() {
            return Err(invalid(format!("duplicate checksum for {name}")));
        }
        let mut digest = [0u8; 32];
        for (index, pair) in bytes[..64].chunks_exact(2).enumerate() {
            let high = (pair[0] as char)
                .to_digit(16)
                .ok_or_else(|| invalid("invalid SHA-256 digest"))?;
            let low = (pair[1] as char)
                .to_digit(16)
                .ok_or_else(|| invalid("invalid SHA-256 digest"))?;
            digest[index] = ((high << 4) | low) as u8;
        }
        found = Some(digest);
    }
    found.ok_or_else(|| invalid(format!("release lacks checksum for {name}")))
}
pub(super) fn verify_digest(file: &mut File, expected: &[u8; 32]) -> Result<(), UpdateError> {
    file.seek(SeekFrom::Start(0))?;
    let mut hasher = DigestWriter(Sha256::new());
    io::copy(file, &mut hasher)?;
    if &hasher.0.finalize()[..] != expected {
        return Err(invalid(
            "release SHA-256 verification failed; installation was not changed",
        ));
    }
    file.seek(SeekFrom::Start(0))?;
    Ok(())
}
