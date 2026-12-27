//! What a terminal printed, on disk: its newest output, up to a size.

use super::*;
use std::{
    ffi::{CString, OsStr, OsString},
    io,
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::Path,
};

/// Between writes, so a program that redraws a line ten times a second, as
/// agents do for as long as they work, costs one a second. A terminal that was
/// quiet for as long is written at once. If this process is killed, the next
/// one has what was still to be written from the terminal's history.
pub(super) const INTERVAL: Duration = Duration::from_secs(1);
/// The same once a transcript has outgrown its size, so a program that never
/// stops printing doesn't keep the disk busy.
const FULL_INTERVAL: Duration = Duration::from_secs(5);

/// How much of a transcript's end is looked up in what its terminal printed.
/// Only a program that prints the same over and over repeats that much. Then
/// the last repeat counts as recorded, so none is recorded twice.
const COMPARED: usize = 4 << 10;
/// Less than this may be in there by chance.
const SURE: usize = 16;
/// Has room for the sizes between what is compared.
const COMPARED_READ: u64 = 64 << 10;

pub(super) struct TranscriptOptions {
    pub(super) path: PathBuf,
    pub(super) max_bytes: u64,
}

/// The newest output of a terminal that another process had before this one.
pub(super) struct Printed {
    pub(super) bytes: Vec<u8>,
    /// Older output than `bytes` is no longer known.
    pub(super) cut: bool,
}

impl TranscriptOptions {
    /// Records first what is missing of `printed`: whoever had the terminal
    /// may have ended with it still in its hands.
    pub(super) fn start(
        self,
        terminal: TerminalId,
        published: &PublishedState,
        printed: Option<Printed>,
    ) -> Result<TranscriptWriter, String> {
        let path = self.path.clone();
        let mut writer = TranscriptWriter::start(self.path, terminal, self.max_bytes)?;
        if let Some(location) = writer.location.take() {
            let _ = published.transcript_location.set(location);
        }
        if let Some(printed) = printed {
            match prior_output::last_recorded(&path, COMPARED_READ) {
                Ok((cut, recorded)) => match unrecorded(&recorded, cut, &printed) {
                    Some(missing) if missing.is_empty() => {}
                    Some(missing) => {
                        tracing::info!(%terminal, bytes = missing.len(), "recording terminal output that the daemon before this one didn't get to");
                        let _ = writer.send(missing);
                    }
                    None => {
                        tracing::debug!(%terminal, "can't tell where recorded terminal output ends");
                    }
                },
                Err(error) => {
                    tracing::warn!(%error, %terminal, "could not read recorded terminal output");
                }
            }
        }
        Ok(writer)
    }
}

/// What clears a terminal's scrollback.
const CLEARED: &[u8] = b"\x1b[3J";

/// What of `printed` came after `recorded`, the end of the terminal's
/// transcript, which lacks its start if `cut`. `None` if that can't be told.
fn unrecorded(recorded: &[u8], cut: bool, printed: &Printed) -> Option<Vec<u8>> {
    // Only the transcript names the terminal's sizes.
    let recorded = without_sizes(recorded);
    let mut bytes = without_sizes(&printed.bytes);
    let (recorded, cut) = match recorded.strip_prefix(TRANSCRIPT_TRUNCATED_MARKER) {
        Some(rest) => (rest, true),
        None => (recorded.as_slice(), cut),
    };
    if !cut && !printed.cut && bytes.starts_with(recorded) {
        return Some(bytes.split_off(recorded.len()));
    }
    let end = &recorded[recorded.len().saturating_sub(COMPARED)..];
    if end.len() < SURE {
        return None;
    }
    let place = |end: &[u8]| Some(memchr::memmem::rfind(&bytes, end)? + end.len());
    let mut through = place(end);
    if through.is_none() {
        // Part of it isn't in `bytes` like that: output from before they began,
        // a cleared scrollback, or a place where an earlier version lost some.
        // The longest end without that is, and so is every shorter one. Where
        // the scrollback was cleared is known, and what a program printed to
        // clear it looks the same, so none of these reaches back across it.
        let end = match memchr::memmem::rfind(end, CLEARED) {
            Some(at) => &end[at + CLEARED.len()..],
            None => end,
        };
        let (mut least, mut beyond) = (SURE, end.len() + 1);
        while least < beyond {
            let length = least.midpoint(beyond);
            match place(&end[end.len() - length..]) {
                Some(found) => {
                    through = Some(found);
                    least = length + 1;
                }
                None => beyond = length,
            }
        }
    }
    Some(bytes.split_off(through?))
}

pub(super) struct TranscriptWriter {
    location: Option<crate::transcript_location::ValidatedTranscript>,
    pending: Arc<Mutex<Pending>>,
    max_bytes: usize,
    /// Holds a wake for as long as there is something the writer has not taken.
    wake: Sender<()>,
    /// Never sent on. Closes with the terminal, which is all that wakes a
    /// writer between two writes: `wake` would for each piece of output.
    open: Sender<()>,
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

/// `printed` without the sizes it names.
fn without_sizes(printed: &[u8]) -> Vec<u8> {
    let mut text = Vec::with_capacity(printed.len());
    let mut from = 0;
    for at in memchr::memmem::find_iter(printed, SIZE) {
        if let Some((length, _)) = opening_size(&printed[at..]) {
            text.extend_from_slice(&printed[from..at]);
            from = at + length;
        }
    }
    text.extend_from_slice(&printed[from..]);
    text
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
        let (open, closed) = crossbeam_channel::bounded::<()>(0);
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
                let mut interval = INTERVAL;
                let mut failed = false;
                let mut unwritten = false;
                let mut next = Instant::now();
                // Ends once the terminal has let go and its last output is
                // written.
                loop {
                    if !unwritten && woken.recv().is_err() {
                        break;
                    }
                    // What is printed meanwhile is written along, and at once
                    // when the terminal lets go.
                    let ended = closed.recv_deadline(next) == Err(RecvTimeoutError::Disconnected);
                    // The output taken below covers the wake it left.
                    let _ = woken.try_recv();
                    // Never held during a write, which would stall the PTY.
                    let Pending { bytes, skipped } =
                        std::mem::take(&mut *given.lock().unwrap_or_else(|p| p.into_inner()));
                    let added = log.add(&bytes, skipped);
                    unwritten = added.is_err();
                    match added {
                        Ok(true) => interval = FULL_INTERVAL,
                        Ok(false) => {}
                        // Such as a full disk. It is written once there is
                        // room.
                        Err(error) => {
                            interval = FULL_INTERVAL;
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
                    next = Instant::now() + interval;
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
            open,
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
        drop((self.wake, self.open));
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
    fn a_transcript_lacks_what_follows_its_end_in_what_was_printed() {
        let lines = |lines: std::ops::Range<usize>| -> Vec<u8> {
            lines
                .flat_map(|line| format!("line {line}\r\n").into_bytes())
                .collect()
        };
        let missing = |recorded: &[u8], cut, bytes: &[u8], older| {
            let printed = Printed {
                bytes: bytes.to_vec(),
                cut: older,
            };
            unrecorded(recorded, cut, &printed).map(|missing| String::from_utf8(missing).unwrap())
        };
        let text = |bytes: Vec<u8>| Some(String::from_utf8(bytes).unwrap());
        let nothing = Some(String::new());
        let all = lines(0..3000);

        // Its start is long gone on both sides, or on one.
        assert_eq!(missing(&lines(900..3000), true, &all, true), nothing);
        assert_eq!(
            missing(&lines(900..2990), true, &all, true),
            text(lines(2990..3000))
        );
        assert_eq!(
            missing(&lines(0..2990), false, &all, false),
            text(lines(2990..3000))
        );
        // The end of a line was written, and a size and a cut on the way.
        let half = lines(0..2990).len() - 4;
        assert_eq!(
            missing(&all[..half], false, &all, true),
            text(all[half..].to_vec())
        );
        let sized = [
            TRANSCRIPT_TRUNCATED_MARKER,
            b"\x1b]7717;cagents-size=80x24\x07",
            &lines(2900..2950),
            b"\x1b]7717;cagents-size=100x30\x07",
            &lines(2950..2990),
            b"\x1b]7717;cagents-size=80x24\x07",
        ]
        .concat();
        assert_eq!(missing(&sized, false, &all, true), text(lines(2990..3000)));

        // All a terminal ever printed, which ends as it began.
        let prompts = b"$ ls\r\na\r\n$ ";
        assert_eq!(missing(b"", false, prompts, false), text(prompts.to_vec()));
        assert_eq!(
            missing(b"$ ", false, prompts, false),
            text(prompts[2..].to_vec())
        );
        assert_eq!(missing(prompts, false, prompts, false), nothing);

        // It opens with what another shell printed, its scrollback was cleared,
        // and an earlier version left something out.
        let with_more = |before: &[u8], more: &[u8], after: &[u8]| {
            let recorded = [before, more, after].concat();
            missing(&recorded, false, &all, false)
        };
        let (start, end) = (lines(0..2980), lines(2980..2990));
        for recorded in [
            with_more(b"$ an earlier shell\r\n", &start, &end),
            with_more(&start, CLEARED, &end),
            with_more(&lines(0..2970), b"", &end),
        ] {
            assert_eq!(recorded, text(lines(2990..3000)));
        }
        let begun = lines(0..5);
        assert_eq!(
            with_more(b"$ an earlier shell\r\n", b"", &begun),
            text(all[begun.len()..].to_vec())
        );

        // It was cleared by a program before, and then by the user.
        let shell = b"~/a/checkout $ ";
        let by_program = [lines(0..50).as_slice(), CLEARED, shell].concat();
        let printed = [by_program.as_slice(), &lines(50..90), shell].concat();
        for (before, after, expected) in [
            (lines(50..88), lines(88..90), text(shell.to_vec())),
            (lines(50..90), shell.to_vec(), None),
        ] {
            let recorded = [by_program.as_slice(), &before, CLEARED, &after].concat();
            assert_eq!(missing(&recorded, false, &printed, false), expected);
        }

        // Whatever can't be placed isn't recorded twice, such as a prompt.
        let busy = [prompts.as_slice(), &lines(0..50), prompts].concat();
        let cleared = [busy.as_slice(), CLEARED, b"$ "].concat();
        let after = [busy.as_slice(), b"ls\r\na\r\n$ "].concat();
        assert_eq!(missing(&cleared, false, &after, false), None);
        assert_eq!(missing(b"something else\r\n", false, &all, true), None);
        assert_eq!(missing(b"something el", false, &all, false), None);
        assert_eq!(missing(b"", false, &all, true), None);
        assert_eq!(
            missing(&lines(0..500), true, &lines(1000..3000), true),
            None
        );
    }

    /// A full transcript is written every few seconds, so a daemon that is
    /// killed has the newest output still in its hands.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_next_daemon_records_what_a_killed_one_had_in_its_hands() {
        use super::super::{
            tests::{shell_session, wait_for_text},
            typed_crash_tests::Holders,
        };
        const FIXTURE: &str = "CAGENTS_TRANSCRIPT_CRASH_FIXTURE";
        const NEXT: &str = "CAGENTS_TRANSCRIPT_CRASH_NEXT";
        const NAME: &str = "terminal::worker::transcript::tests::the_next_daemon_records_what_a_killed_one_had_in_its_hands";

        if let Some(directory) = std::env::var_os(FIXTURE) {
            let directory = PathBuf::from(directory);
            let path = directory.join("terminal.log");
            let name = Uuid::new_v4().to_string();
            let proof = crate::model::HostSessionProof {
                host_session_id: crate::model::HostSessionId::new(name.clone()),
                boot_id: crate::daemon::read_boot_id().unwrap(),
                host_incarnation: crate::model::HostIncarnation::new(name),
            };
            let paths = crate::daemon::RuntimePaths::discover().unwrap();
            let _lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
            let holders = paths.directory.join("holders");
            let records = crate::terminal::holder::discover(&holders, &proof.boot_id).unwrap();
            let next = std::env::var_os(NEXT).is_some();
            assert_eq!(records.len(), usize::from(next));
            let (mut recovery, adoption) = if let [record] = records.as_slice() {
                let socket = crate::terminal::holder::socket(&holders, record.terminal);
                let (mut recovery, _) = holder::inspect(&socket, record, &proof).unwrap();
                recovery.previous_sources.push(recovery.source.clone());
                (recovery, Some(socket))
            } else {
                let mut source = shell_session(
                    "stty -echo; echo ready; i=0; while read -r last; do \
                     while [ $i -lt $last ]; do i=$((i+1)); echo \"line $i\"; done; done",
                );
                source.transcript_path = Some(path.clone());
                (
                    crate::terminal::holder::Recovery {
                        source,
                        previous_sources: Vec::new(),
                        relaunches: Vec::new(),
                        options: crate::terminal::TerminalSpawnOptions::default(),
                        execution_environment: None,
                        execution_recipe: None,
                        archived_history: None,
                        launched_ceiling: None,
                    },
                    None,
                )
            };
            recovery.source.continuity = crate::model::TerminalContinuity::DetachedSameBoot {
                host_session_id: proof.host_session_id,
                boot_id: proof.boot_id,
                host_incarnation: proof.host_incarnation,
            };
            let handle = TerminalHandle::spawn(
                recovery.source.clone(),
                TerminalConfig {
                    holder_recovery: Some(recovery),
                    adoption,
                    transcript_max_bytes: 8192,
                    ..TerminalConfig::default()
                },
                |_| {},
            )
            .unwrap();
            if !next {
                wait_for_text(&handle, "ready");
                handle.input(b"2000\n").unwrap();
                crate::test_timing::eventually("a full transcript", || {
                    fs::read(&path)
                        .is_ok_and(|recorded| recorded.starts_with(TRANSCRIPT_TRUNCATED_MARKER))
                });
                handle.input(b"2020\n").unwrap();
                wait_for_text(&handle, "line 2020");
                fs::write(directory.join("shown"), "").unwrap();
                // Ends with the test if that doesn't kill it.
                let _ = io::Read::read(&mut io::stdin(), &mut [0]);
                return;
            }
            wait_for_text(&handle, "line 2020");
            handle.input(b"2040\n").unwrap();
            wait_for_text(&handle, "line 2040");
            handle.preserve_for_restart().unwrap();
            return;
        }

        let directory = tempfile::tempdir().unwrap();
        let _holders = Holders::under(directory.path());
        let daemon = || {
            let mut daemon = std::process::Command::new(std::env::current_exe().unwrap());
            daemon
                .args(["--exact", NAME, "--nocapture"])
                .stdin(std::process::Stdio::piped())
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .env("HOME", directory.path())
                .env("XDG_RUNTIME_DIR", directory.path())
                .env(FIXTURE, directory.path());
            daemon
        };
        let recorded = || {
            let recorded = fs::read(directory.path().join("terminal.log")).unwrap();
            String::from_utf8(without_sizes(&recorded)).unwrap()
        };
        let mut killed = daemon().spawn().unwrap();
        crate::test_timing::eventually("the first daemon's output", || {
            assert_eq!(killed.try_wait().unwrap(), None);
            directory.path().join("shown").exists()
        });
        killed.kill().unwrap();
        killed.wait().unwrap();
        println!(
            "the killed daemon {} its last line",
            if recorded().contains("line 2020\r\n") {
                "recorded"
            } else {
                "didn't record"
            }
        );

        let mut next = daemon().env(NEXT, "1").spawn().unwrap();
        let mut ended = None;
        crate::test_timing::eventually("the next daemon's end", || {
            ended = next.try_wait().unwrap();
            ended.is_some()
        });
        assert!(ended.unwrap().success());
        let recorded = recorded();
        let kept = recorded
            .strip_prefix(std::str::from_utf8(TRANSCRIPT_TRUNCATED_MARKER).unwrap())
            .unwrap();
        let printed: String = (1..=2040).map(|line| format!("line {line}\r\n")).collect();
        assert!(kept.contains("line 2000\r\n"));
        assert!(printed.ends_with(kept), "{kept}");
    }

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
