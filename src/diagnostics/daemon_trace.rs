//! Retain daemon warning and error metadata without formatting event fields.
use super::{Event, Product, Recorder, SourceText, TraceLevel, bounded, source_path, transient};
use std::{
    io,
    panic::Location,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
        mpsc::{self, SyncSender, TrySendError},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use tracing::{Level, Subscriber};
use tracing_subscriber::{
    EnvFilter, Layer,
    filter::LevelFilter,
    layer::{Context, SubscriberExt},
    util::SubscriberInitExt,
};

const PENDING_EVENTS: usize = 32;
const LOG_UNAVAILABLE: &str = "cagentsd: private warning and error diagnostics are unavailable";

enum Work {
    Append(Event),
    Finish,
}

struct Events {
    pending: SyncSender<Work>,
    skipped: Arc<AtomicU32>,
}

/// Flush admitted records before an ordinary daemon process exit.
pub struct Writer {
    pending: SyncSender<Work>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for Writer {
    fn drop(&mut self) {
        let _ = self.pending.send(Work::Finish);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn add_skipped(skipped: &AtomicU32, count: u32) {
    let _ = skipped.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |previous| {
        Some(previous.saturating_add(count))
    });
}

impl<S: Subscriber> Layer<S> for Events {
    fn on_event(&self, event: &tracing::Event<'_>, _context: Context<'_, S>) {
        let metadata = event.metadata();
        let level = match *metadata.level() {
            Level::WARN => TraceLevel::Warn,
            Level::ERROR => TraceLevel::Error,
            _ => return,
        };
        // The log bridge has no static source location and carries the real
        // location as dynamic data. Only persist native tracing metadata.
        let (Some(file), Some(line)) = (metadata.file(), metadata.line()) else {
            return;
        };
        let at = SourceText(bounded(&format!("{}:{line}", source_path(file))));
        let name = metadata.name();
        let event = Event::DaemonTrace {
            level,
            at,
            // The tracing macros name unnamed events "event FILE:LINE".
            name: (!name.starts_with("event ")).then(|| SourceText(bounded(name))),
        };
        // The broker or a provider callback can emit this while it owns a
        // lock. Keep all filesystem work off those threads.
        if let Err(TrySendError::Full(_)) = self.pending.try_send(Work::Append(event)) {
            add_skipped(&self.skipped, 1);
        }
    }
}

fn start(mut recorder: Recorder) -> io::Result<(Events, Writer)> {
    let (pending, events) = mpsc::sync_channel(PENDING_EVENTS);
    let skipped = Arc::new(AtomicU32::new(0));
    let skipped_for_writer = skipped.clone();
    let thread = thread::Builder::new()
        .name("cagents-daemon-trace".into())
        .spawn(move || {
            while let Ok(Work::Append(event)) = events.recv() {
                let mut skipped = skipped_for_writer.swap(0, Ordering::Relaxed);
                if let Err(error) = recorder.append_with_gap(event, &mut skipped) {
                    if transient(&error) {
                        add_skipped(&skipped_for_writer, skipped.saturating_add(1));
                    } else {
                        eprintln!("{LOG_UNAVAILABLE}");
                        return;
                    }
                }
            }
            let count = skipped_for_writer.swap(0, Ordering::Relaxed);
            if count > 0 {
                let _ = recorder.append_with_gap(Event::EventsSkipped { count }, &mut 0);
            }
        })?;
    Ok((
        Events {
            pending: pending.clone(),
            skipped,
        },
        Writer {
            pending,
            thread: Some(thread),
        },
    ))
}

/// Runs `append` on the daemon's log directory from whichever thread or
/// process it is called in, without the subscriber.
fn append_now(append: impl FnOnce(&Path) -> io::Result<()>) {
    // A test must not write to the log of whoever runs it.
    if cfg!(any(test, feature = "test-support")) {
        return;
    }
    let recorded = super::state_path().and_then(|path| append(&path.join("daemon-events")));
    if recorded.is_err() {
        eprintln!("{LOG_UNAVAILABLE}");
    }
}

fn append_once(directory: &Path, event: Event) -> io::Result<()> {
    Recorder::open_version(directory, Product::Daemon, crate::version())?
        .append_with_gap(event, &mut 0)
}

/// Appends `event`, trying again for `limit` while the failure is one that
/// passes. The daemon's own writer keeps the log locked while it syncs, which
/// on a slow disk takes longer than one append waits for the lock.
fn append_retrying(directory: &Path, event: &Event, limit: Duration) -> io::Result<()> {
    let started = Instant::now();
    loop {
        match append_once(directory, event.clone()) {
            Err(error) if transient(&error) && started.elapsed() < limit => {
                thread::sleep(RETRY_INTERVAL);
            }
            result => return result,
        }
    }
}

/// Appends that a stop left `pid` running. The daemon's helpers have no
/// subscriber, so this writes for itself, from whichever process stopped it.
#[doc(hidden)]
pub fn record_left_running(pid: i32, reason: &'static str) {
    let reason = SourceText(bounded(reason));
    append_now(|directory| append_once(directory, Event::LeftRunning { pid, reason }));
}

/// How long a daemon about to abort waits for its reason to be written. A
/// stuck disk or a stopped writer must not keep it from ending.
const STALL_WRITE_LIMIT: Duration = Duration::from_secs(5);
const RETRY_INTERVAL: Duration = Duration::from_millis(20);

/// Records the lock the daemon is about to abort over, and where it was taken.
/// Returns once that is on disk, or after [`STALL_WRITE_LIMIT`].
#[doc(hidden)]
pub fn record_lock_stall(lock: &'static str, holder: Option<&'static Location<'static>>) {
    let event = lock_stall(lock, holder);
    within(STALL_WRITE_LIMIT, move || {
        append_now(|directory| append_retrying(directory, &event, STALL_WRITE_LIMIT));
    });
}

fn lock_stall(lock: &'static str, holder: Option<&'static Location<'static>>) -> Event {
    Event::LockStall {
        lock: SourceText(bounded(lock)),
        holder: holder.map(SourceText::location),
    }
}

/// Runs `work` on its own thread and waits for it at most `limit`.
pub(super) fn within(limit: Duration, work: impl FnOnce() + Send + 'static) {
    let (done, finished) = mpsc::sync_channel(1);
    let spawned = thread::Builder::new()
        .name("cagents-last-record".into())
        .spawn(move || {
            work();
            let _ = done.send(());
        });
    if spawned.is_ok() {
        let _ = finished.recv_timeout(limit);
    }
}

/// Install the daemon subscriber. Raw stderr keeps its local debug filter.
/// The separate private sink records only static warning and error metadata.
pub fn install(default_filter: &str) -> Option<Writer> {
    let opened = super::state_path()
        .and_then(|path| {
            Recorder::open_version(
                &path.join("daemon-events"),
                Product::Daemon,
                crate::version(),
            )
        })
        .and_then(start)
        .inspect_err(|_| eprintln!("{LOG_UNAVAILABLE}"))
        .ok();
    let (events, writer) = opened.unzip();
    let debug = super::local_debug().then(|| {
        tracing_subscriber::fmt::layer()
            .with_ansi(false)
            .with_writer(io::stderr)
            .with_filter(
                EnvFilter::try_from_default_env()
                    .unwrap_or_else(|_| EnvFilter::new(default_filter)),
            )
    });
    if tracing_subscriber::registry()
        .with(debug)
        .with(events.map(|events| events.with_filter(LevelFilter::WARN)))
        .try_init()
        .is_err()
    {
        return None;
    }
    writer
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::PermissionsExt};

    #[test]
    fn daemon_traces_survive_restart_without_event_values() {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("cagents/diagnostics/daemon-events");
        let secret = "a private conversation prompt".to_owned();
        for level in [Level::WARN, Level::ERROR] {
            let (events, writer) =
                start(Recorder::open(&directory, Product::Daemon).unwrap()).unwrap();
            tracing::subscriber::with_default(
                tracing_subscriber::registry().with(events.with_filter(LevelFilter::WARN)),
                || {
                    tracing::info!("discard_info");
                    if level == Level::WARN {
                        tracing::warn!(name: "The restarted conversation did not take over its agent", text = %secret, "provider returned {secret}");
                    } else {
                        tracing::error!(text = %secret, "provider returned {secret}");
                    }
                },
            );
            drop(writer);
        }
        let path = directory.join("cagentsd.0.jsonl");
        let text = fs::read_to_string(&path).unwrap();
        assert!(!text.contains(&secret));
        assert!(!text.contains("discard_info"));
        assert!(!text.contains("provider returned"));
        assert_eq!(
            fs::metadata(path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let records: Vec<super::super::Record> = text
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert!(matches!(
            records.as_slice(),
            [
                super::super::Record { event: Event::DaemonTrace { level: TraceLevel::Warn, at, name: Some(name) }, .. },
                super::super::Record { event: Event::DaemonTrace { level: TraceLevel::Error, name: None, .. }, .. }
            ] if at.as_str().contains("daemon_trace.rs:") && name.as_str() == "The restarted conversation did not take over its agent"
        ));
        assert_ne!(records[0].run, records[1].run);
    }

    #[test]
    fn a_lock_stall_names_its_lock_and_holder() {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("cagents/diagnostics/daemon-events");
        let mut recorder = Recorder::open(&directory, Product::Daemon).unwrap();
        recorder
            .append(lock_stall("host_state", Some(Location::caller())))
            .unwrap();
        let text = fs::read_to_string(directory.join("cagentsd.0.jsonl")).unwrap();
        let record: super::super::Record = serde_json::from_str(text.trim_end()).unwrap();
        assert!(matches!(
            record.event,
            Event::LockStall { lock, holder: Some(holder) }
                if lock.as_str() == "host_state" && holder.as_str().contains("daemon_trace.rs:")
        ));
    }

    #[test]
    fn a_lock_stall_is_recorded_once_a_slow_writer_unlocks_the_log() {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("cagents/diagnostics/daemon-events");
        // Creates the log and its lock.
        append_once(&directory, Event::Ready).unwrap();
        let lock = || {
            let file = fs::File::open(directory.join("cagentsd.lock")).unwrap();
            super::super::Lock::acquire(file, true).unwrap()
        };
        let stall = lock_stall("host_state", None);

        let held = lock();
        let error = append_retrying(&directory, &stall, Duration::ZERO).unwrap_err();
        assert!(transient(&error));
        let writer = thread::spawn(move || {
            // Several times what one append waits for the lock.
            thread::sleep(Duration::from_millis(300));
            drop(held);
        });
        append_retrying(&directory, &stall, Duration::from_secs(30)).unwrap();
        writer.join().unwrap();

        let text = fs::read_to_string(directory.join("cagentsd.0.jsonl")).unwrap();
        assert_eq!(text.matches("lock_stall").count(), 1);
    }

    #[test]
    fn a_last_record_that_cannot_be_written_does_not_hold_its_caller() {
        let (release, held) = mpsc::channel::<()>();
        within(Duration::from_millis(20), move || {
            let _ = held.recv();
        });
        // `within` returned while the write was still stuck.
        release.send(()).unwrap();

        let (wrote, written) = mpsc::channel();
        within(Duration::from_secs(30), move || wrote.send(()).unwrap());
        written.try_recv().unwrap();
    }
}
