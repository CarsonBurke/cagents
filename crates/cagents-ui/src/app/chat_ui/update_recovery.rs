//! Panes that wait on the daemon's startup recovery after an update.
//!
//! While a new daemon restores the conversations an update carried over, and
//! when that restore fails and is held for recovery, it refuses requests that
//! would touch them (`chat::Recovery::UpdateRecovery`), and the shared
//! workspace that admits saved panes may not connect. Both look the same from
//! a pane, and neither is anything wrong with the pane's own conversation, so
//! the window asks the daemon which it is (`StartupState`, which it answers in
//! either case). Each such pane then says which, and once the daemon reports
//! that its recovery has finished, panes it refused reopen, or let their
//! message be sent, without anyone having to find out that they can.
use super::*;
use crate::terminal::ipc::StartupState;

/// How often a window asks while the daemon restores what the update carried.
const WAITING_EVERY: Duration = Duration::from_secs(2);
/// How often it asks otherwise: a held restore lasts as long as its daemon,
/// and while panes still wait after the daemon said it is ready, or could not
/// answer, a later daemon can start out holding its restore.
const SETTLED_EVERY: Duration = Duration::from_secs(10);

/// What the daemon last said about its update restore, for a pane that
/// waits on it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::app) enum UpdateWait {
    /// The daemon has not said, could not be asked, or says it is ready.
    #[default]
    Unconfirmed,
    /// Still restoring what the update carried over.
    Restoring,
    /// The restore failed and the daemon holds it for recovery.
    Held,
}

pub(super) const RESTORING_TITLE: &str = "Reopening after the update";
pub(super) const HELD_TITLE: &str = "Held after the update";
const RESTORING: &str = "cagents is still reopening conversations after the update.";
/// The hold lasts as long as the daemon that holds it, so nothing here says
/// it ends by itself. A pane may learn of the hold after the window's
/// retained notice is gone, so it carries the same steps.
const HELD: &str = "The update couldn't reopen every conversation, so cagents is holding them as they were. Nothing was closed or deleted.";
const HELD_STEPS: &str = "To end the hold, let the held sessions finish or close them, then run \"cagents daemon stop\" on the computer that runs them and reopen cagents.";

impl UpdateWait {
    fn of(state: &StartupState) -> Self {
        match state {
            StartupState::Ready => Self::Unconfirmed,
            StartupState::Restoring { .. } => Self::Restoring,
            StartupState::Retained { .. } => Self::Held,
        }
    }

    /// Whether the daemon says the refusal still stands, so a retry would
    /// only meet it again.
    pub(super) fn holds(self) -> bool {
        self != Self::Unconfirmed
    }

    /// The caption under a refusal that waits on the update.
    pub(super) fn guidance(self, draft: bool) -> &'static str {
        match (self, draft) {
            // The pane's notice already says it is reopening after the
            // update, and the message box why nothing can be sent yet.
            (Self::Restoring, false) => "",
            (Self::Restoring, true) => {
                "Your message is kept here, and you can send it once that finishes."
            }
            (Self::Held, false) => {
                "The update couldn't reopen every conversation, so cagents is holding this one as it was. Nothing was closed or deleted, and any unsent message is kept here. New conversations can start meanwhile. To end the hold, let the held sessions finish or close them, then run \"cagents daemon stop\" on the computer that runs them and reopen cagents."
            }
            (Self::Held, true) => {
                "Your message wasn't sent and is kept here: cagents is holding conversations from the update, and this one can't start during the hold. To end the hold, let the held sessions finish or close them, then run \"cagents daemon stop\" on the computer that runs them and reopen cagents."
            }
            // The action is on the button beside it, whose label differs
            // between a pane and a pane that has no conversation yet.
            (Self::Unconfirmed, false) => {
                "This conversation tried to open while cagents was still reopening conversations after the update. Nothing in it changed."
            }
            (Self::Unconfirmed, true) => {
                "Your message wasn't sent: cagents was still reopening conversations after the update. It's kept here."
            }
        }
    }

    /// What a saved pane still waiting for its workspace says about it: a
    /// title when the update is the reason, and the sentence under it.
    /// `held` says why the pane's view itself is not admitted yet, when the
    /// update is not the reason.
    pub(super) fn admission(self, held: Option<&str>) -> (Option<&'static str>, String) {
        const DRAFT_KEPT: &str = "Your unsent draft is kept here.";
        match (self, held) {
            (Self::Unconfirmed, Some(held)) => (None, format!("{held} {DRAFT_KEPT}")),
            (Self::Restoring, _) => (
                Some(RESTORING_TITLE),
                format!("{RESTORING} This pane reopens when that finishes. {DRAFT_KEPT}"),
            ),
            (Self::Held, _) => (
                Some(HELD_TITLE),
                format!("{HELD} {HELD_STEPS} {DRAFT_KEPT}"),
            ),
            (Self::Unconfirmed, None) => (
                None,
                format!("This pane reopens when cagents reconnects to its workspace. {DRAFT_KEPT}"),
            ),
        }
    }
}

/// Why the daemon did not say where its update restore stands.
#[derive(Clone, Debug)]
pub struct Unanswered {
    pub(super) reason: String,
    /// The device could not be reached, which says nothing of its daemon: a
    /// hold it reported may well stand. Never for this computer, whose
    /// daemon is gone when it can't be reached.
    pub(super) away: bool,
}

/// The window's question to the daemon: at most one out, and at most one
/// due later.
#[derive(Debug, Default)]
pub(super) struct Watch {
    pub(super) wait: UpdateWait,
    asking: bool,
    scheduled: bool,
    /// A verified Ready answer whose pane retries still need the workspace.
    deferred_release: bool,
}

impl Cagents {
    /// Asks the daemon about its update restore when a pane waits on it and
    /// no question is already out or due.
    pub(in crate::app) fn watch_update_recovery(&mut self) -> Task<Message> {
        if self.chat_ui.update_recovery.asking || !self.waits_on_update_recovery() {
            return Task::none();
        }
        self.chat_ui.update_recovery.asking = true;
        let endpoint = crate::device::registry().primary();
        cosmic::task::future(async move {
            let answer = tokio::task::spawn_blocking(move || {
                // This question must never start a daemon, here or on the
                // device this window shows.
                let socket = endpoint
                    .existing_socket_path()
                    .map_err(|error| error.to_string())?;
                crate::control::ControlClient::connect(&socket)
                    .and_then(|mut client| client.startup_state())
                    .map_err(|error| error.to_string())
            })
            .await
            .map_err(|error| error.to_string())
            .and_then(|answer| answer)
            .map_err(|reason| Unanswered {
                reason,
                away: endpoint.is_remote() && !endpoint.existing_daemon_missing(),
            });
            action(Action::UpdateRecoveryAnswered(answer))
        })
    }

    /// A start the daemon just refused for its update restore. Whatever it
    /// said before, its recovery stood a moment ago, so no pane offers to
    /// try again before it is asked; until it answers, panes say that it is
    /// still reopening conversations.
    pub(super) fn update_refused(&mut self) -> Task<Message> {
        self.chat_ui.update_recovery.deferred_release = false;
        if !self.chat_ui.update_recovery.wait.holds() {
            self.set_update_wait(UpdateWait::Restoring);
        }
        self.watch_update_recovery()
    }

    fn set_update_wait(&mut self, wait: UpdateWait) {
        self.chat_ui.update_recovery.wait = wait;
        for runtime in self.cards.values_mut() {
            if let CardRuntime::Chat(runtime) = runtime {
                runtime.update_wait = wait;
            }
        }
    }

    /// Whether any pane waits on the daemon's update restore: a saved pane
    /// its workspace has not admitted, or a start the restore refused.
    pub(in crate::app) fn waits_on_update_recovery(&self) -> bool {
        // A kept draft copy is never admitted, so it waits on nothing.
        self.durable
            .pending_chat_admissions
            .keys()
            .any(|card| !self.is_retained_chat_copy(*card))
            || self.update_refusals_stand()
    }

    /// Whether any pane holds a start the update restore refused.
    fn update_refusals_stand(&self) -> bool {
        self.cards.values().any(|runtime| {
            matches!(runtime, CardRuntime::Chat(runtime)
                if runtime.start_blocked == Some(blocked_recovery::Reopen::UpdateRecovery))
        }) || self
            .chat_ui
            .blocked_starts
            .values()
            .any(|blocked| blocked.reopen == blocked_recovery::Reopen::UpdateRecovery)
    }

    pub(super) fn update_recovery_answered(
        &mut self,
        answer: Result<StartupState, Unanswered>,
    ) -> Task<Message> {
        self.chat_ui.update_recovery.asking = false;
        if !matches!(&answer, Ok(StartupState::Ready)) {
            self.chat_ui.update_recovery.deferred_release = false;
        }
        let wait = match &answer {
            Ok(state) => UpdateWait::of(state),
            Err(Unanswered { reason, away }) => {
                tracing::debug!(%reason, away, "could not ask the daemon about its update restore");
                if *away {
                    self.chat_ui.update_recovery.wait
                } else {
                    UpdateWait::Unconfirmed
                }
            }
        };
        self.set_update_wait(wait);
        // Releasing changes what panes show and start, which the answer
        // itself, scoped to the visible panes, does not project.
        let released = if matches!(answer, Ok(StartupState::Ready)) && self.update_refusals_stand()
        {
            cosmic::task::message(action(Action::UpdateRecoveryReady))
        } else {
            Task::none()
        };
        // A question already due asks soon enough.
        if self.chat_ui.update_recovery.scheduled || !self.waits_on_update_recovery() {
            return released;
        }
        self.chat_ui.update_recovery.scheduled = true;
        let every = if wait == UpdateWait::Restoring {
            WAITING_EVERY
        } else {
            SETTLED_EVERY
        };
        Task::batch([
            released,
            cosmic::task::future(async move {
                tokio::time::sleep(every).await;
                action(Action::UpdateRecoveryDue)
            }),
        ])
    }

    pub(super) fn update_recovery_due(&mut self) -> Task<Message> {
        self.chat_ui.update_recovery.scheduled = false;
        self.watch_update_recovery()
    }

    pub(in crate::app) fn replay_workspace_update_recovery(&mut self) -> Task<Message> {
        if self.chat_ui.update_recovery.deferred_release {
            self.release_update_recovery()
        } else {
            Task::none()
        }
    }

    /// The daemon finished its recovery: what it refused is admitted now. A
    /// first message is the reader's to send again, so it only gets its Send
    /// back; a saved conversation reopens, as it would have at startup.
    pub(super) fn release_update_recovery(&mut self) -> Task<Message> {
        // While the window is preparing to close for another update, keep
        // the refusals. The watch will try again if the update is cancelled.
        if self.window_exit.update_prepared || self.chat_ui.update_recovery.wait.holds() {
            return Task::none();
        }
        if self.workspace_write_held() {
            self.chat_ui.update_recovery.deferred_release = true;
            return Task::none();
        }
        self.chat_ui.update_recovery.deferred_release = false;
        let mut releases = Vec::new();
        let cards = self.cards.keys().copied().collect::<Vec<_>>();
        for card in cards {
            if let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&card)
                && runtime.start_blocked == Some(blocked_recovery::Reopen::UpdateRecovery)
            {
                runtime.start_blocked = None;
                if runtime.is_draft() {
                    runtime.error = None;
                } else {
                    let target = runtime.target;
                    let session = runtime.session.clone();
                    // An agent's pane rejoins the agent the daemon restored,
                    // and starts nothing beside it (see `reattach`).
                    releases.push(if self.chat_runs_as_open_agent(card, &session) {
                        // Nothing is left for a later release to retry.
                        self.chat_ui.blocked_starts.remove(&card);
                        self.chat_connection_lost(card, Instant::now())
                    } else {
                        self.handle_chat_ui_inner(Action::Reconnect(target))
                    });
                }
            } else if self
                .chat_ui
                .blocked_starts
                .get(&card)
                .is_some_and(|blocked| blocked.reopen == blocked_recovery::Reopen::UpdateRecovery)
            {
                self.chat_ui.blocked_starts.remove(&card);
                releases.push(self.retry_card(card));
            }
        }
        Task::batch(releases)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verified_update_ready_keeps_its_reconnect_until_the_workspace_is_writable() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card =
            super::super::tests::live_chat_for_provider(&mut app, Provider::Claude, Some("thread"));
        let target = super::super::tests::chat_runtime(&app, card).target;
        let runtime = app.chat_runtime_mut(target).unwrap();
        runtime.start_blocked = Some(blocked_recovery::Reopen::UpdateRecovery);
        runtime.disconnected = true;
        app.set_workspace_reopening(Some(
            crate::app::shared_views::WorkspaceReopening::Unverified,
        ));

        drop(app.handle_chat_ui(Action::UpdateRecoveryReady));
        drop(app.replay_workspace_update_recovery());
        assert_eq!(
            super::super::tests::chat_runtime(&app, card).start_blocked,
            Some(blocked_recovery::Reopen::UpdateRecovery),
        );
        assert!(!app.chat_start_pending(card));

        app.set_workspace_reopening(None);
        drop(app.replay_workspace_update_recovery());
        let attempt = app
            .chat_ui
            .attempt(card)
            .expect("the saved chat reconnects when writable")
            .target;
        assert!(
            super::super::tests::chat_runtime(&app, card)
                .start_blocked
                .is_none()
        );
        assert!(!app.chat_ui.update_recovery.deferred_release);
        drop(app.replay_workspace_update_recovery());
        assert_eq!(app.chat_ui.attempt(card).unwrap().target, attempt);
    }

    /// A device window learns of the hold as a local one does, so it says
    /// that the daemon holds the conversation instead of offering a retry
    /// that can only be refused again.
    #[test]
    fn a_device_window_asks_its_daemon_about_the_update_restore() {
        const CHILD: &str = "CAGENTS_TEST_DEVICE_WINDOW_UPDATE_RECOVERY";
        const TEST: &str = "app::chat_ui::update_recovery::tests::a_device_window_asks_its_daemon_about_the_update_restore";
        // The window's device is the process's, so it is chosen in one of
        // this test's own.
        if std::env::var_os(CHILD).is_none() {
            let root = tempfile::tempdir().unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", TEST, "--nocapture"])
                .env(CHILD, "1")
                .env("XDG_CONFIG_HOME", root.path().join("config"))
                .env("XDG_DATA_HOME", root.path().join("data"))
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
            return;
        }
        crate::device::save(crate::device::Device {
            name: "recovery-test".into(),
            host: "build-host".into(),
            executable: "cagents".into(),
        })
        .unwrap();
        crate::device::select(Some("recovery-test")).unwrap();
        assert!(crate::device::is_remote());

        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card =
            super::super::tests::live_chat_for_provider(&mut app, Provider::Claude, Some("thread"));
        let target = super::super::tests::chat_runtime(&app, card).target;
        let runtime = app.chat_runtime_mut(target).unwrap();
        runtime.start_blocked = Some(blocked_recovery::Reopen::UpdateRecovery);
        runtime.disconnected = true;

        // Dropped unrun: the question itself would open the device's bridge.
        drop(app.update_refused());
        assert!(app.chat_ui.update_recovery.asking, "the daemon is asked");
        assert_eq!(app.chat_ui.update_recovery.wait, UpdateWait::Restoring);
        assert!(app.chat_retry_blocked(card));

        drop(app.update_recovery_answered(Ok(StartupState::Retained {
            detail: "an original terminal was not restored".into(),
        })));
        assert_eq!(
            super::super::tests::chat_runtime(&app, card).update_wait,
            UpdateWait::Held
        );
        assert!(app.chat_retry_blocked(card), "a retry meets the hold again");

        // Losing the device for a moment does not end its daemon's hold.
        let unanswered = |away| {
            Err(Unanswered {
                reason: "the connection closed".into(),
                away,
            })
        };
        drop(app.update_recovery_answered(unanswered(true)));
        assert_eq!(app.chat_ui.update_recovery.wait, UpdateWait::Held);
        assert!(app.chat_retry_blocked(card));

        // A daemon known to be gone holds nothing.
        drop(app.update_recovery_answered(unanswered(false)));
        assert_eq!(app.chat_ui.update_recovery.wait, UpdateWait::Unconfirmed);
        assert!(!app.chat_retry_blocked(card));
    }
}
