//! Tells the windows watching notifications when automations change, so an
//! Automations pane reads them as they change instead of asking every few
//! seconds.

use std::{
    path::PathBuf,
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use crate::{
    host::{model::AutomationsChanged, service, state::HostLock},
    terminal_ipc::ServerMessage,
};

/// How long a change waits for the rest of its burst, such as a firing's run
/// starting beside its receipt, so a window reads once for all of it.
const SETTLE: Duration = Duration::from_millis(150);
/// The least time between notices, so a steady stream of commits, such as
/// many automation agents running at once, has windows read at most once a
/// second rather than after every commit.
const SPACING: Duration = Duration::from_secs(1);
/// How often an idle notifier notices it was stopped.
const STOP_CHECK: Duration = Duration::from_secs(30);
const RETRY: Duration = Duration::from_secs(1);
/// How long the notifier waits for a commit it was told of to land.
const LANDING: Duration = Duration::from_secs(5);

/// Waits until no connection to `database` is committing, so a commit whose
/// hook counted it has landed before windows read it. A writer holds the
/// write lock until its commit is durable, which can outlast [`SETTLE`] on a
/// busy disk. The connection is opened once, on first use.
fn landed(database: &PathBuf, connection: &mut Option<rusqlite::Connection>) {
    if connection.is_none() {
        *connection = rusqlite::Connection::open_with_flags(
            database,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .and_then(|db| db.busy_timeout(LANDING).map(|()| db))
        .inspect_err(|error| tracing::debug!(%error, "automation changes are told without waiting for their commits"))
        .ok();
    }
    if let Some(db) = connection
        && let Err(error) = db.execute_batch("BEGIN IMMEDIATE; ROLLBACK;")
    {
        tracing::debug!(%error, "an automation change is told before its commit was seen to land");
        let _ = db.execute_batch("ROLLBACK;");
    }
}

/// Sends [`ServerMessage::AutomationsChanged`] once it starts, and after each
/// burst of commits that changed automations, until dropped.
pub(in crate::host) struct Notices {
    stopped: Arc<AtomicBool>,
}

impl Notices {
    pub(in crate::host) fn start(
        host: Weak<HostLock>,
        changed: Arc<AutomationsChanged>,
        database: PathBuf,
    ) -> Result<Self, String> {
        let stopped = Arc::new(AtomicBool::new(false));
        let stop = Arc::clone(&stopped);
        // Nothing has been told yet: changes made while no notifier ran,
        // such as recovering runs while the workspace reopened, are told as
        // soon as it starts.
        let mut seen = None;
        let mut connection = None;
        let mut told: Option<std::time::Instant> = None;
        service::spawn("automation-changes", RETRY, move || {
            if let Some(seen) = seen {
                let now = changed.wait_past(seen, STOP_CHECK);
                if stop.load(Ordering::Acquire) {
                    return service::Next::Stop;
                }
                if now == seen {
                    return if host.strong_count() == 0 {
                        service::Next::Stop
                    } else {
                        service::Next::Continue
                    };
                }
            }
            // Lets the rest of a burst gather, and no sooner than SPACING
            // after the last notice.
            let spaced = told.map_or(Duration::ZERO, |told| {
                SPACING.saturating_sub(told.elapsed())
            });
            std::thread::sleep(SETTLE.max(spaced));
            seen = Some(changed.generation());
            landed(&database, &mut connection);
            let Some(host) = host.upgrade() else {
                return service::Next::Stop;
            };
            if !stop.load(Ordering::Acquire) {
                // The steward queue is among them: work was marked for it, or
                // a run ending left room for the next item.
                super::merges::automations_changed(&host);
                host.watchers()
                    .notify_window_watchers(ServerMessage::AutomationsChanged);
                told = Some(std::time::Instant::now());
            }
            service::Next::Continue
        })
        .map_err(|error| error.to_string())?;
        Ok(Self { stopped })
    }
}

impl Drop for Notices {
    /// A notifier that outlives its broker, waiting out [`STOP_CHECK`], sends
    /// nothing more, so a restarted broker's notifier is the only one heard.
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use super::*;
    use crate::{host::delivery::DeliveryQueue, notifications::Presence};

    fn next(delivery: &Arc<DeliveryQueue>) -> Option<ServerMessage> {
        let (sent, received) = mpsc::channel();
        let delivery = Arc::clone(delivery);
        std::thread::spawn(move || {
            let _ = sent.send(delivery.pop().map(|envelope| envelope.into_message()));
        });
        received
            .recv_timeout(Duration::from_secs(10))
            .expect("the notifier answers")
    }

    #[test]
    fn a_burst_of_changes_tells_watching_windows_once() {
        let directory = tempfile::tempdir().unwrap();
        let changed = AutomationsChanged::for_database(&directory.path().join("model.sqlite3"));
        let host = service::test_host();
        let (watching, unwatched) = {
            let mut host = host.lock().unwrap();
            let watching = host.register_client(1);
            let unwatched = host.register_client(2);
            host.watch_notifications(
                1,
                Presence {
                    window: "primary".into(),
                    application: Default::default(),
                    focused_target: None,
                    sessions: Vec::new(),
                    focused: None,
                },
            );
            (watching, unwatched)
        };
        let database = directory.path().join("model.sqlite3");
        rusqlite::Connection::open(&database).unwrap();
        let notices =
            Notices::start(Arc::downgrade(&host), Arc::clone(&changed), database).unwrap();
        assert_eq!(
            next(&watching),
            Some(ServerMessage::AutomationsChanged),
            "what changed before it started"
        );

        // A firing's receipt and its run's start, committed together.
        changed.notify();
        changed.notify();
        assert_eq!(next(&watching), Some(ServerMessage::AutomationsChanged));
        changed.notify();
        assert_eq!(next(&watching), Some(ServerMessage::AutomationsChanged));
        drop(notices);
        watching.close_after_drain();
        assert_eq!(next(&watching), None, "the burst was told once");
        unwatched.close_after_drain();
        assert_eq!(next(&unwatched), None);
    }

    /// A change counted as its commit begins is told once the commit lands,
    /// however long that takes, so the window reads what it committed.
    #[test]
    fn a_change_is_told_once_its_commit_lands() {
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("model.sqlite3");
        let changed = AutomationsChanged::for_database(&database);
        let writer = rusqlite::Connection::open(&database).unwrap();
        writer.execute_batch("PRAGMA journal_mode=WAL;").unwrap();
        let host = service::test_host();
        let watching = {
            let mut host = host.lock().unwrap();
            let watching = host.register_client(1);
            host.watch_notifications(
                1,
                Presence {
                    window: "primary".into(),
                    application: Default::default(),
                    focused_target: None,
                    sessions: Vec::new(),
                    focused: None,
                },
            );
            watching
        };
        let (sent, told) = mpsc::channel();
        {
            let watching = Arc::clone(&watching);
            std::thread::spawn(move || {
                while let Some(envelope) = watching.pop() {
                    let _ = sent.send(envelope.into_message());
                }
            });
        }
        let _notices =
            Notices::start(Arc::downgrade(&host), Arc::clone(&changed), database).unwrap();
        assert_eq!(
            told.recv_timeout(Duration::from_secs(10)),
            Ok(ServerMessage::AutomationsChanged)
        );

        // The commit hook has counted the change; the commit is still
        // landing.
        writer.execute_batch("BEGIN IMMEDIATE;").unwrap();
        changed.notify();
        assert!(
            told.recv_timeout(SETTLE * 4).is_err(),
            "nothing is told before the commit lands"
        );
        writer.execute_batch("COMMIT;").unwrap();
        assert_eq!(
            told.recv_timeout(Duration::from_secs(10)),
            Ok(ServerMessage::AutomationsChanged)
        );
        watching.close_after_drain();
    }
}
