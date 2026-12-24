//! What a terminal printed, on disk: its newest output, up to a size.

use super::*;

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
        let written = file
            .metadata()
            .map_err(|error| format!("inspect transcript {}: {error}", path.display()))?
            .len();
        let pending = Arc::new(Mutex::new(Pending::default()));
        let (wake, woken) = crossbeam_channel::bounded(1);
        let given = Arc::clone(&pending);
        let keep = usize::try_from(max_bytes).unwrap_or(usize::MAX);
        let worker = thread::Builder::new()
            .name("terminal-transcript-writer".into())
            .spawn(move || {
                let mut log = Log {
                    file: &file,
                    written,
                    max_bytes,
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
    written: u64,
    max_bytes: u64,
}

impl Log<'_> {
    /// Records `bytes`, which follow what is recorded unless output between
    /// was `skipped`. Whether the older half made room for them.
    fn add(&mut self, bytes: &[u8], skipped: bool) -> std::io::Result<bool> {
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
        // In place: a file that replaced it would not be the one others
        // opened. The newest output is on the disk before its older copy goes,
        // or a power cut could take both.
        self.file.write_all_at(&recorded, 0)?;
        self.file.sync_data()?;
        self.written = recorded.len() as u64;
        self.file.set_len(self.written)?;
        Ok(true)
    }
}
