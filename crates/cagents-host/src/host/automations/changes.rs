//! Tells the windows watching notifications when automations change, so an
//! Automations pane reads them as they change instead of asking every few
//! seconds.

use std::{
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
/// How often an idle notifier notices it was stopped.
const STOP_CHECK: Duration = Duration::from_secs(30);
const RETRY: Duration = Duration::from_secs(1);

/// Sends [`ServerMessage::AutomationsChanged`] after each burst of commits
/// that changed automations, until dropped.
pub(in crate::host) struct Notices {
    stopped: Arc<AtomicBool>,
}

impl Notices {
    pub(in crate::host) fn start(
        host: Weak<HostLock>,
        changed: Arc<AutomationsChanged>,
    ) -> Result<Self, String> {
        let stopped = Arc::new(AtomicBool::new(false));
        let stop = Arc::clone(&stopped);
        let mut seen = changed.generation();
        service::spawn("automation-changes", RETRY, move || {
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
            std::thread::sleep(SETTLE);
            seen = changed.generation();
            let Some(host) = host.upgrade() else {
                return service::Next::Stop;
            };
            if !stop.load(Ordering::Acquire) {
                host.lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .notify_window_watchers(ServerMessage::AutomationsChanged);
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
        let notices = Notices::start(Arc::downgrade(&host), Arc::clone(&changed)).unwrap();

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
}
