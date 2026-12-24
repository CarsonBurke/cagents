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
        let worker = thread::Builder::new()
            .name("terminal-transcript-writer".into())
            .spawn(move || {
                let mut log = Log {
                    file: &file,
                    written,
                    max_bytes,
                };
                let mut next: Option<Instant> = None;
                let mut spaced = false;
                let mut failed = false;
                // Ends once the terminal has let go and its last output is
                // written.
                while woken.recv().is_ok() {
                    // What wakes it meanwhile is written along, and at once
                    // when the terminal lets go.
                    if let Some(next) = next {
                        while woken.recv_deadline(next).is_ok() {}
                    }
                    // Never held during a write, which would stall the PTY.
                    let Pending { bytes, skipped } =
                        std::mem::take(&mut *given.lock().unwrap_or_else(|p| p.into_inner()));
                    match log.add(&bytes, skipped) {
                        Ok(full) => spaced |= full,
                        // Such as a full disk. Later output is recorded once
                        // there is room.
                        Err(error) => {
                            spaced = true;
                            if !std::mem::replace(&mut failed, true) {
                                tracing::warn!(%error, %terminal, "could not record terminal output");
                            }
                        }
                    }
                    next = spaced.then(|| Instant::now() + FULL_INTERVAL);
                }
            })
            .map_err(|error| format!("start transcript writer: {error}"))?;
        Ok(Self {
            location,
            pending,
            max_bytes: usize::try_from(max_bytes).unwrap_or(usize::MAX),
            wake,
            worker,
        })
    }

    /// Hands output over without waiting for the disk. Only a dead writer
    /// thread reports an error.
    pub(super) fn send(&self, bytes: Vec<u8>) -> Result<(), ()> {
        {
            let mut pending = self.pending.lock().unwrap_or_else(|p| p.into_inner());
            if pending.bytes.is_empty() {
                pending.bytes = bytes;
            } else {
                pending.bytes.extend_from_slice(&bytes);
            }
            if pending.bytes.len() > self.max_bytes {
                let older = pending.bytes.len() - self.max_bytes / 2;
                pending.bytes.drain(..older);
                pending.skipped = true;
            }
        }
        match self.wake.try_send(()) {
            // The wake already waiting covers this output too.
            Ok(()) | Err(TrySendError::Full(())) => Ok(()),
            Err(TrySendError::Disconnected(())) => Err(()),
        }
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
        let earlier = if skipped {
            0
        } else {
            self.written.min(keep.saturating_sub(bytes.len()) as u64)
        };
        let mut kept = vec![0; earlier as usize];
        self.file.read_exact_at(&mut kept, self.written - earlier)?;
        kept.extend_from_slice(&bytes[bytes.len().saturating_sub(keep)..]);
        // From a line's start.
        let start = kept
            .iter()
            .position(|&byte| byte == b'\n')
            .map_or(0, |end| end + 1);
        let recorded = [TRANSCRIPT_TRUNCATED_MARKER, &kept[start..]].concat();
        // In place: a file that replaced it would not be the one others
        // opened, and one cut first would be empty after a power cut.
        self.file.write_all_at(&recorded, 0)?;
        self.written = recorded.len() as u64;
        self.file.set_len(self.written)?;
        Ok(true)
    }
}
