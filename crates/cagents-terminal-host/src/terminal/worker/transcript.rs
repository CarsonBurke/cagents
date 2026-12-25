//! What a terminal printed, on disk: its newest output, up to a size.

use super::*;
use std::{
    ffi::{CString, OsStr, OsString},
    io,
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::Path,
};

/// Between writes once a transcript has outgrown its size, so a program that
/// never stops printing doesn't keep the disk busy.
const FULL_INTERVAL: Duration = Duration::from_secs(5);

pub(super) struct TranscriptOptions {
    pub(super) path: PathBuf,
    pub(super) max_bytes: u64,
}

impl TranscriptOptions {
    pub(super) fn start(
        self,
        terminal: TerminalId,
        published: &PublishedState,
    ) -> Result<TranscriptWriter, String> {
        let mut writer = TranscriptWriter::start(self.path, terminal, self.max_bytes)?;
        if let Some(location) = writer.location.take() {
            let _ = published.transcript_location.set(location);
        }
        Ok(writer)
    }
}

pub(super) struct TranscriptWriter {
    location: Option<crate::transcript_location::ValidatedTranscript>,
    pending: Arc<Mutex<Pending>>,
    max_bytes: usize,
    /// Holds a wake for as long as there is something the writer has not taken.
    wake: Sender<()>,
    worker: JoinHandle<()>,
}

/// Output the writer has yet to take, the newest `max_bytes` of it, so output
/// is recorded however long the disk takes, and in how many pieces it came
/// makes no difference.
#[derive(Default)]
struct Pending {
    bytes: Vec<u8>,
    /// Older output than `bytes` was dropped unwritten.
    skipped: bool,
}

impl Pending {
    fn add(&mut self, bytes: Vec<u8>, max_bytes: usize) {
        if self.bytes.is_empty() {
            self.bytes = bytes;
        } else {
            self.bytes.extend_from_slice(&bytes);
        }
        if self.bytes.len() > max_bytes {
            self.bytes = end_of(&self.bytes, max_bytes / 2);
            self.skipped = true;
        }
    }
}

/// Opens the size of the terminal the output after it was printed on, which is
/// how that is drawn again. An OSC string of our own, which terminals ignore.
const SIZE: &[u8] = b"\x1b]7717;cagents-size=";

/// Reads the size that `printed` opens with, and how long it is in there.
pub(super) fn opening_size(printed: &[u8]) -> Option<(usize, (u16, u16))> {
    let size = printed.strip_prefix(SIZE)?;
    let end = size.iter().take(12).position(|&byte| byte == b'\x07')?;
    let (columns, rows) = std::str::from_utf8(&size[..end]).ok()?.split_once('x')?;
    let within = |text: &str| text.parse().ok().filter(|size| (1..=2000).contains(size));
    Some((SIZE.len() + end + 1, (within(columns)?, within(rows)?)))
}

/// The last size `printed` names, as it names it.
pub(super) fn last_size(printed: &[u8]) -> &[u8] {
    printed
        .iter()
        .enumerate()
        .rev()
        .filter(|&(_, &byte)| byte == b'\x1b')
        .find_map(|(at, _)| {
            let (length, _) = opening_size(&printed[at..])?;
            Some(&printed[at..at + length])
        })
        .unwrap_or_default()
}

/// The last `keep` bytes of `printed`, from a line's start, after the size
/// they were printed at.
pub(super) fn end_of(printed: &[u8], keep: usize) -> Vec<u8> {
    let mut start = printed.len().saturating_sub(keep);
    if start == 0 {
        return printed.to_vec();
    }
    if let Some(end) = printed[start..].iter().position(|&byte| byte == b'\n') {
        start += end + 1;
    }
    [last_size(&printed[..start]), &printed[start..]].concat()
}

/// Hidden non-`.log` sibling compaction path for `path`: `.<file_name>.compact`.
pub(super) fn staged_compaction_path(path: &Path) -> Option<PathBuf> {
    let (parent, _, staged_name) = compaction_names(path)?;
    Some(parent.join(staged_name))
}

fn compaction_names(path: &Path) -> Option<(PathBuf, OsString, OsString)> {
    let file_name = path.file_name()?;
    let parent = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
        _ => PathBuf::from("."),
    };
    let mut staged_name = OsString::from(".");
    staged_name.push(file_name);
    staged_name.push(".compact");
    let mut tmp_name = staged_name.clone();
    tmp_name.push(".tmp");
    Some((parent, tmp_name, staged_name))
}

fn staged_read_limit(max_bytes: u64) -> u64 {
    max_bytes
        .saturating_add(TRANSCRIPT_TRUNCATED_MARKER.len() as u64)
        .saturating_add(4096)
}

fn c_name(name: &OsStr) -> io::Result<CString> {
    CString::new(name.as_bytes()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid transcript sibling name",
        )
    })
}

fn write_private_tmp(
    parent: &crate::fs_safety::Root,
    tmp_name: &OsStr,
    bytes: &[u8],
) -> io::Result<()> {
    let _ = crate::fs_safety::unlink_within(parent, tmp_name);
    let raw_name = c_name(tmp_name)?;
    let fd = crate::descriptor::openat(
        parent.descriptor(),
        &raw_name,
        libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        0o600 as libc::mode_t,
    )?;
    let mut tmp = File::from(fd);
    let written = tmp.write_all(bytes).and_then(|()| tmp.sync_all());
    drop(tmp);
    if let Err(error) = written {
        let _ = crate::fs_safety::unlink_within(parent, tmp_name);
        return Err(error);
    }
    Ok(())
}

fn apply_in_place(file: &File, recorded: &[u8]) -> io::Result<u64> {
    file.write_all_at(recorded, 0)?;
    file.set_len(recorded.len() as u64)?;
    file.sync_data()?;
    Ok(recorded.len() as u64)
}

/// Puts the compacted output in place of what `file` holds, then lets go of
/// its staged copy. Whatever fails, doing it again is safe.
fn apply_staged(
    file: &File,
    parent: &crate::fs_safety::Root,
    staged_name: &OsStr,
    recorded: &[u8],
) -> io::Result<u64> {
    let written = apply_in_place(file, recorded)?;
    unlink_staged(parent, staged_name)?;
    crate::fs_safety::sync_directory(parent)?;
    Ok(written)
}

fn unlink_staged(parent: &crate::fs_safety::Root, staged_name: &OsStr) -> io::Result<()> {
    match crate::fs_safety::unlink_within(parent, staged_name) {
        Ok(()) => Ok(()),
        Err(error) if error.is_not_found() => Ok(()),
        Err(error) => Err(io::Error::other(error)),
    }
}

fn read_staged(
    parent: &crate::fs_safety::Root,
    staged_name: &OsStr,
    limit: u64,
) -> io::Result<Option<Vec<u8>>> {
    let raw_name = c_name(staged_name)?;
    let fd = match crate::descriptor::openat(
        parent.descriptor(),
        &raw_name,
        libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        0,
    ) {
        Ok(fd) => fd,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let mut staged = File::from(fd);
    let staged_path = parent.path().join(staged_name);
    crate::secure_file::validate_private_open_file(&staged_path, &staged)?;
    if staged.metadata()?.mode() & 0o777 != 0o600 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "staged transcript {} is not mode 0600",
                staged_path.display()
            ),
        ));
    }
    let bytes = crate::fs_safety::read_bounded(&mut staged, limit)?;
    if bytes.len() as u64 > limit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "staged transcript {} exceeds size limit",
                staged_path.display()
            ),
        ));
    }
    Ok(Some(bytes))
}

impl TranscriptWriter {
    pub(super) fn start(
        path: PathBuf,
        terminal: TerminalId,
        max_bytes: u64,
    ) -> Result<Self, String> {
        let file = open_private_read_write_file(&path)
            .map_err(|error| format!("open transcript {}: {error}", path.display()))?;
        // A second writer could not know where this one writes next. Readers
        // do not lock.
        let file = crate::instance::owned_file_lock(file, libc::LOCK_EX | libc::LOCK_NB)
            .map_err(|error| format!("lock transcript {}: {error}", path.display()))?;
        let location = crate::transcript_location::capture(terminal, &path, &file);
        let (parent_path, tmp_name, staged_name) = compaction_names(&path)
            .ok_or_else(|| format!("transcript {} has no file name", path.display()))?;
        let parent = crate::fs_safety::Root::open_local(&parent_path).map_err(|error| {
            format!(
                "open transcript directory {}: {error}",
                parent_path.display()
            )
        })?;
        // Clean any interrupted Phase 1 temporary before recovering or appending.
        let _ = crate::fs_safety::unlink_within(&parent, &tmp_name);
        let mut written = file
            .metadata()
            .map_err(|error| format!("inspect transcript {}: {error}", path.display()))?
            .len();
        // Nothing about a compaction that was cut short keeps the terminal
        // from starting.
        let mut staged_pending = false;
        match read_staged(&parent, &staged_name, staged_read_limit(max_bytes)) {
            Ok(None) => {}
            Ok(Some(staged)) => match apply_staged(&file, &parent, &staged_name, &staged) {
                Ok(applied) => written = applied,
                Err(error) => {
                    tracing::warn!(%error, %terminal, "could not finish compacting terminal output");
                    staged_pending = true;
                }
            },
            Err(error) => {
                tracing::warn!(%error, %terminal, "could not read compacted terminal output");
                let mut aside = staged_name.clone();
                aside.push(".unreadable");
                let _ = crate::fs_safety::rename_within_or_errno(&parent, &staged_name, &aside);
            }
        }
        let pending = Arc::new(Mutex::new(Pending::default()));
        let (wake, woken) = crossbeam_channel::bounded(1);
        let given = Arc::clone(&pending);
        let keep = usize::try_from(max_bytes).unwrap_or(usize::MAX);
        let worker = thread::Builder::new()
            .name("terminal-transcript-writer".into())
            .spawn(move || {
                let mut log = Log {
                    file: &file,
                    parent: &parent,
                    tmp_name: &tmp_name,
                    staged_name: &staged_name,
                    written,
                    max_bytes,
                    staged_pending,
                    #[cfg(test)]
                    fail_phase2_once: false,
                };
                let mut spaced = false;
                let mut failed = false;
                let mut unwritten = false;
                let mut next = Instant::now();
                // Ends once the terminal has let go and its last output is
                // written.
                loop {
                    if !unwritten && woken.recv().is_err() {
                        break;
                    }
                    // What wakes it meanwhile is written along, and at once
                    // when the terminal lets go.
                    let ended = spaced
                        && loop {
                            match woken.recv_deadline(next) {
                                Ok(()) => {}
                                Err(error) => break error == RecvTimeoutError::Disconnected,
                            }
                        };
                    // Never held during a write, which would stall the PTY.
                    let Pending { bytes, skipped } =
                        std::mem::take(&mut *given.lock().unwrap_or_else(|p| p.into_inner()));
                    let added = log.add(&bytes, skipped);
                    unwritten = added.is_err();
                    match added {
                        Ok(full) => spaced |= full,
                        // Such as a full disk. It is written once there is
                        // room.
                        Err(error) => {
                            spaced = true;
                            if !std::mem::replace(&mut failed, true) {
                                tracing::warn!(%error, %terminal, "could not record terminal output");
                            }
                            let mut pending = given.lock().unwrap_or_else(|p| p.into_inner());
                            let since = std::mem::replace(
                                &mut *pending,
                                Pending { bytes, skipped },
                            );
                            pending.add(since.bytes, keep);
                            pending.skipped |= since.skipped;
                        }
                    }
                    next = Instant::now() + FULL_INTERVAL;
                    if ended {
                        break;
                    }
                }
            })
            .map_err(|error| format!("start transcript writer: {error}"))?;
        Ok(Self {
            location,
            pending,
            max_bytes: keep,
            wake,
            worker,
        })
    }

    /// Hands output over without waiting for the disk. Only a dead writer
    /// thread reports an error.
    pub(super) fn send(&self, bytes: Vec<u8>) -> Result<(), ()> {
        self.pending
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .add(bytes, self.max_bytes);
        match self.wake.try_send(()) {
            // The wake already waiting covers this output too.
            Ok(()) | Err(TrySendError::Full(())) => Ok(()),
            Err(TrySendError::Disconnected(())) => Err(()),
        }
    }

    /// Notes the size what follows is printed at.
    pub(super) fn send_size(&self, size: TerminalSize) -> Result<(), ()> {
        let size = format!("{}x{}\x07", size.columns, size.rows);
        self.send([SIZE, size.as_bytes()].concat())
    }

    pub(super) fn finish(self) {
        drop(self.wake);
        let _ = self.worker.join();
    }
}

struct Log<'a> {
    file: &'a File,
    parent: &'a crate::fs_safety::Root,
    tmp_name: &'a OsStr,
    staged_name: &'a OsStr,
    written: u64,
    max_bytes: u64,
    staged_pending: bool,
    #[cfg(test)]
    fail_phase2_once: bool,
}

impl Log<'_> {
    fn finish_pending_staged(&mut self) -> io::Result<()> {
        if let Some(staged) = read_staged(
            self.parent,
            self.staged_name,
            staged_read_limit(self.max_bytes),
        )? {
            self.written = apply_staged(self.file, self.parent, self.staged_name, &staged)?;
        } else {
            crate::fs_safety::sync_directory(self.parent)?;
            self.written = self.file.metadata()?.len();
        }
        self.staged_pending = false;
        Ok(())
    }

    /// Records `bytes`, which follow what is recorded unless output between
    /// was `skipped`. Whether the older half made room for them.
    fn add(&mut self, bytes: &[u8], skipped: bool) -> io::Result<bool> {
        if self.staged_pending {
            self.finish_pending_staged()?;
        }
        let full = skipped || self.written + bytes.len() as u64 > self.max_bytes;
        if !full {
            self.file.write_all_at(bytes, self.written)?;
            self.written += bytes.len() as u64;
            return Ok(false);
        }
        let keep = usize::try_from(self.max_bytes / 2).unwrap_or(usize::MAX);
        let earlier = self.written.min(self.max_bytes);
        let mut printed = vec![0; earlier as usize];
        self.file
            .read_exact_at(&mut printed, self.written - earlier)?;
        if skipped {
            // Of what is recorded, only the size still holds, unless `bytes`
            // open with the one that followed.
            printed = match opening_size(bytes) {
                Some(_) => Vec::new(),
                None => last_size(&printed).to_vec(),
            };
        }
        printed.extend_from_slice(bytes);
        let recorded = [TRANSCRIPT_TRUNCATED_MARKER, &end_of(&printed, keep)].concat();
        // Phase 1: commit the compacted image to a hidden private sibling
        // before touching the in-place `.log` inode.
        write_private_tmp(self.parent, self.tmp_name, &recorded)?;
        if let Err(error) =
            crate::fs_safety::rename_within_or_errno(self.parent, self.tmp_name, self.staged_name)
        {
            let _ = crate::fs_safety::unlink_within(self.parent, self.tmp_name);
            return Err(error);
        }
        // Phase 2: apply in place so `<terminal>.log` keeps its inode for
        // `LOCK_EX` and `ValidatedTranscript`, then retire the staged copy.
        // `bytes` are recorded in that copy from here on, so a failure is not
        // the caller's: it would record them a second time.
        self.staged_pending = true;
        match self.apply_compacted(&recorded) {
            Ok(written) => {
                self.written = written;
                self.staged_pending = false;
            }
            Err(error) => {
                tracing::warn!(%error, "could not finish compacting terminal output");
            }
        }
        Ok(true)
    }

    fn apply_compacted(&mut self, recorded: &[u8]) -> io::Result<u64> {
        crate::fs_safety::sync_directory(self.parent)?;
        #[cfg(test)]
        if std::mem::take(&mut self.fail_phase2_once) {
            // Simulate a mid-Phase-2 failure after partial overwrite.
            let partial = recorded.len().min(8);
            self.file.write_all_at(&recorded[..partial], 0)?;
            return Err(io::Error::other("injected phase 2 transcript failure"));
        }
        apply_staged(self.file, self.parent, self.staged_name, recorded)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn crash_between_write_and_truncate_recovers_staged_and_preserves_inode() {
        let temp = tempfile::tempdir().unwrap();
        crate::secure_file::prepare_private_directory(temp.path()).unwrap();
        let path = temp.path().join("terminal.log");
        let file = open_private_read_write_file(&path).unwrap();
        let original_inode = file.metadata().unwrap().ino();
        let old = b"old-line-1-padding-to-exceed-truncated-marker-and-newest\n\
            old-line-2-padding-to-exceed-truncated-marker-and-newest\n\
            old-line-3-padding-to-exceed-truncated-marker-and-newest\n";
        file.write_all_at(old, 0).unwrap();
        file.sync_data().unwrap();

        let (parent_path, tmp_name, staged_name) = compaction_names(&path).unwrap();
        let parent = crate::fs_safety::Root::open_local(&parent_path).unwrap();
        let newest = [TRANSCRIPT_TRUNCATED_MARKER, b"newest-line\n"].concat();
        // Phase 1 committed staged copy.
        write_private_tmp(&parent, &tmp_name, &newest).unwrap();
        crate::fs_safety::rename_within_or_errno(&parent, &tmp_name, &staged_name).unwrap();
        crate::fs_safety::sync_directory(&parent).unwrap();
        // Simulate crash after write_all_at(0) BEFORE set_len: `.log` has a
        // mixed prefix + stale tail, while staged copy holds the exact result.
        file.write_all_at(&newest, 0).unwrap();
        assert!(file.metadata().unwrap().len() > newest.len() as u64);
        drop(file);

        // prior_output::recorded reads the intact staged copy before recovery.
        let staged_path = staged_compaction_path(&path).unwrap();
        assert!(staged_path.exists());
        let (cut, prior) = prior_output::recorded(&path).unwrap();
        assert!(!cut);
        assert_eq!(prior, newest);

        // Starting a new TranscriptWriter finishes recovery in place on the
        // exact same inode and removes the staged sibling.
        let writer = TranscriptWriter::start(path.clone(), TerminalId::new(), 1024).unwrap();
        writer.send(b"after-recovery\n".to_vec()).unwrap();
        writer.finish();

        let after_meta = fs::metadata(&path).unwrap();
        assert_eq!(after_meta.ino(), original_inode);
        assert!(!staged_path.exists());
        let expected = [newest.as_slice(), b"after-recovery\n"].concat();
        assert_eq!(fs::read(&path).unwrap(), expected);
    }

    #[test]
    fn start_cleans_stale_compact_tmp_file() {
        let temp = tempfile::tempdir().unwrap();
        crate::secure_file::prepare_private_directory(temp.path()).unwrap();
        let path = temp.path().join("terminal.log");
        let file = open_private_read_write_file(&path).unwrap();
        file.write_all_at(b"intact\n", 0).unwrap();
        drop(file);

        let (parent_path, tmp_name, _) = compaction_names(&path).unwrap();
        let parent = crate::fs_safety::Root::open_local(&parent_path).unwrap();
        write_private_tmp(&parent, &tmp_name, b"partial-tmp").unwrap();
        let tmp_path = parent_path.join(&tmp_name);
        assert!(tmp_path.exists());

        let writer = TranscriptWriter::start(path.clone(), TerminalId::new(), 1024).unwrap();
        writer.finish();

        assert!(!tmp_path.exists());
        assert_eq!(fs::read(&path).unwrap(), b"intact\n");
    }

    #[test]
    fn phase2_error_retry_recovers_staged_without_corrupting_log() {
        let temp = tempfile::tempdir().unwrap();
        crate::secure_file::prepare_private_directory(temp.path()).unwrap();
        let path = temp.path().join("terminal.log");
        let file = open_private_read_write_file(&path).unwrap();
        let original_inode = file.metadata().unwrap().ino();
        let (parent_path, tmp_name, staged_name) = compaction_names(&path).unwrap();
        let parent = crate::fs_safety::Root::open_local(&parent_path).unwrap();

        let mut log = Log {
            file: &file,
            parent: &parent,
            tmp_name: &tmp_name,
            staged_name: &staged_name,
            written: 0,
            max_bytes: 64,
            staged_pending: false,
            fail_phase2_once: false,
        };
        assert!(
            !log.add(b"line-0001\nline-0002\nline-0003\nline-0004\n", false)
                .unwrap()
        );
        log.fail_phase2_once = true;
        // Triggers compaction (> 64 bytes); Phase 1 succeeds, Phase 2 fails
        // after partial overwrite.
        // The staged copy holds the output, so the writer isn't told to give
        // it again.
        assert!(
            log.add(b"line-0005\nline-0006\nline-0007\nline-0008\n", false)
                .unwrap()
        );
        assert!(log.staged_pending);
        let staged_path = staged_compaction_path(&path).unwrap();
        assert!(staged_path.exists());
        let staged_bytes = fs::read(&staged_path).unwrap();
        assert!(staged_bytes.starts_with(TRANSCRIPT_TRUNCATED_MARKER));
        assert!(staged_bytes.ends_with(b"line-0008\n"));

        // Retry with new output finishes Phase 2 from staged cleanly before
        // appending, preserving the inode and never keeping corrupted bytes.
        let _ = log.add(b"line-0009\n", false).unwrap();
        assert!(!log.staged_pending);
        assert!(!staged_path.exists());
        assert_eq!(file.metadata().unwrap().ino(), original_inode);
        let final_bytes = fs::read(&path).unwrap();
        assert!(final_bytes.starts_with(TRANSCRIPT_TRUNCATED_MARKER));
        assert!(final_bytes.ends_with(b"line-0009\n"));
        assert_eq!(
            final_bytes
                .windows(b"line-0008\n".len())
                .filter(|window| *window == b"line-0008\n")
                .count(),
            1
        );
    }

    #[test]
    fn a_compacted_copy_nobody_can_read_keeps_no_terminal_from_starting() {
        let temp = tempfile::tempdir().unwrap();
        crate::secure_file::prepare_private_directory(temp.path()).unwrap();
        let path = temp.path().join("terminal.log");
        let file = open_private_read_write_file(&path).unwrap();
        file.write_all_at(b"intact\n", 0).unwrap();
        drop(file);
        let staged = staged_compaction_path(&path).unwrap();
        fs::create_dir(&staged).unwrap();

        assert_eq!(
            prior_output::recorded(&path).unwrap(),
            (false, b"intact\n".to_vec())
        );
        let writer = TranscriptWriter::start(path.clone(), TerminalId::new(), 1024).unwrap();
        writer.send(b"more\n".to_vec()).unwrap();
        writer.finish();
        assert!(!staged.exists());
        assert_eq!(fs::read(&path).unwrap(), b"intact\nmore\n");
    }
}
