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
use crate::app::terminal_rejoin::Refused;
use crate::device::DeviceEndpoint;
use crate::terminal::ipc::StartupState;

/// How often a window asks while the daemon restores what the update carried.
const WAITING_EVERY: Duration = Duration::from_secs(2);
/// How often it asks otherwise: a held restore lasts as long as its daemon, a
/// device out of reach is rarely back within seconds, and while panes still
/// wait after the daemon said it is ready, or could not answer, a later daemon
/// can start out holding its restore.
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
/// What a saved pane says of its draft while it waits.
pub(super) const DRAFT_KEPT: &str = "Your unsent draft is kept here.";
pub(super) const HELD_TITLE: &str = "Not reopened after the update";
const RESTORING: &str = "cagents is still reopening chats after the update.";
/// The hold lasts as long as the daemon that holds it, so nothing here says
/// it ends by itself.
const HELD: &str = "The update couldn't reopen some chats. Any that were still running were left running, and nothing was deleted.";

/// How the reader ends a hold. A pane may learn of it after the window's
/// retained notice is gone, so it carries the same steps. In a window showing
/// `device` they name it: run where the window is, the command would stop this
/// computer's daemon instead, while it is this window that has to reopen.
fn held_steps(device: Option<&str>) -> String {
    let stop = device.map_or_else(
        || "run \"cagents daemon stop\" and reopen cagents".to_owned(),
        |device| format!("run \"cagents daemon stop\" on {device} and reopen cagents here"),
    );
    format!(
        "To get them back, let the chats and terminals that weren't reopened finish or close them, then {stop}. That also closes any you started since."
    )
}

/// The name of the device this window shows, if it isn't this computer.
fn shown_device() -> Option<&'static str> {
    crate::device::selected().map(|device| device.name.as_str())
}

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
    pub(super) fn guidance(self, draft: bool) -> String {
        let text = match (self, draft) {
            // The pane's notice already says it is reopening after the
            // update, and the message box why nothing can be sent yet.
            (Self::Restoring, false) => "",
            (Self::Restoring, true) => {
                "Your message is kept here, and you can send it once that finishes."
            }
            (Self::Held, false) => {
                "The update couldn't reopen some chats, and this is one of them. Nothing was deleted, and any unsent message is kept here. You can start new chats meanwhile."
            }
            (Self::Held, true) => {
                "Your message wasn't sent and is kept here: the update couldn't reopen some chats, and this one can't start until that is settled."
            }
            // The action is on the button beside it, whose label differs
            // between a pane and a pane that has no conversation yet.
            (Self::Unconfirmed, false) => {
                "This chat tried to open while cagents was still reopening chats after the update. Nothing in it changed."
            }
            (Self::Unconfirmed, true) => {
                "Your message wasn't sent: cagents was still reopening chats after the update. It's kept here."
            }
        };
        if self == Self::Held {
            format!("{text} {}", held_steps(shown_device()))
        } else {
            text.to_owned()
        }
    }

    /// What a saved pane still waiting for its workspace says about it: a
    /// title when the update is the reason, and the sentence under it.
    /// `held` says why the pane's view itself is not admitted yet, when the
    /// update is not the reason. `unsent`: the pane keeps something unsent.
    pub(super) fn admission(
        self,
        held: Option<&str>,
        unsent: bool,
    ) -> (Option<&'static str>, String) {
        let (title, mut text) = match (self, held) {
            (Self::Unconfirmed, Some(held)) => (None, held.to_owned()),
            (Self::Restoring, _) => (
                Some(RESTORING_TITLE),
                format!("{RESTORING} This pane reopens when that finishes."),
            ),
            (Self::Held, _) => (
                Some(HELD_TITLE),
                format!("{HELD} {}", held_steps(shown_device())),
            ),
            (Self::Unconfirmed, None) => (
                None,
                "This pane reopens when cagents reconnects.".to_owned(),
            ),
        };
        if unsent {
            text.push(' ');
            text.push_str(DRAFT_KEPT);
        }
        (title, text)
    }
}

/// Why the daemon did not say where its update restore stands.
#[derive(Clone, Debug)]
pub struct Unanswered {
    pub(super) reason: String,
    /// The device could not be reached, which says nothing of its daemon: a
    /// hold it reported may well stand. Never for this computer, whose
    /// daemon is gone when it can't be reached, nor for a daemon that
    /// answered with an error: what an earlier one said is no longer known
    /// to hold.
    pub(super) away: bool,
}

impl Unanswered {
    /// `remote`: the daemon asked is on another device.
    fn new(refused: Refused, remote: bool) -> Self {
        let away = remote && matches!(refused, Refused::Unreached(_));
        let (Refused::Unreached(reason) | Refused::NoDaemon(reason) | Refused::Answered(reason)) =
            refused;
        Self { reason, away }
    }
}

/// Asks the daemon at `endpoint` where its update restore stands. The
/// question must never start a daemon, here or on a device.
fn ask(endpoint: DeviceEndpoint) -> Result<StartupState, Refused> {
    // Only this computer's end of the connection can fail here, before
    // anything is asked of the daemon.
    let socket = endpoint
        .existing_socket_path()
        .map_err(|error| Refused::Unreached(error.to_string()))?;
    crate::control::ControlClient::connect(&socket)
        .and_then(|mut client| client.startup_state())
        .map_err(|error| Refused::connecting(error, endpoint.existing_daemon_missing()))
}

/// How long after `answer` the window asks again.
fn ask_again_after(answer: &Result<StartupState, Unanswered>) -> Duration {
    match answer {
        Ok(StartupState::Restoring { .. }) => WAITING_EVERY,
        Ok(StartupState::Ready | StartupState::Retained { .. }) | Err(_) => SETTLED_EVERY,
    }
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
            let answer = tokio::task::spawn_blocking(move || ask(endpoint))
                .await
                .map_err(|error| Refused::Unreached(error.to_string()))
                .and_then(|answer| answer)
                .map_err(|refused| Unanswered::new(refused, endpoint.is_remote()));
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
                tracing::debug!(%reason, away, "could not ask the background service about its update restore");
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
        let every = ask_again_after(&answer);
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
                    // Nobody asked for one that this window never connected
                    // to and only went back to as it opened.
                    let restoring = runtime.handle().is_none()
                        && runtime.connect == saved_view::Connect::Unasked
                        && session.launch.opens_saved_history();
                    // An agent's pane rejoins the agent the daemon restored,
                    // and starts nothing beside it (see `reattach`).
                    if self.chat_awaiting_admission(card) {
                        // It connects once it is open, and nobody pressed
                        // anything it would have to answer.
                        continue;
                    }
                    releases.push(if self.chat_runs_as_open_agent(card, &session) {
                        // Nothing is left for a later release to retry.
                        self.chat_ui.blocked_starts.remove(&card);
                        self.chat_connection_lost(card, Instant::now())
                    } else if restoring
                        && self.chat_retry_intent(card, &session) == chat::Intent::Restore
                    {
                        self.chat_ui.blocked_starts.remove(&card);
                        if let Some(runtime) = self.chat_runtime_mut(target) {
                            runtime.error = None;
                            runtime.connect = saved_view::Connect::Restoring;
                        }
                        self.start_chat(card, session, chat::Intent::Restore, None, false)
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
    use crate::control::ControlError;
    use crate::terminal::ipc::FrameError;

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

        // The steps end the hold where it is, not where the window is.
        for text in [
            UpdateWait::Held.guidance(false),
            UpdateWait::Held.guidance(true),
            UpdateWait::Held.admission(None, true).1,
        ] {
            assert!(
                text.contains(
                    "run \"cagents daemon stop\" on recovery-test and reopen cagents here."
                ),
                "{text}"
            );
        }

        // Losing the device for a moment does not end its daemon's hold.
        let failed = |error, daemon_missing| {
            Err(Unanswered::new(
                Refused::connecting(error, daemon_missing),
                crate::device::is_remote(),
            ))
        };
        drop(app.update_recovery_answered(failed(ControlError::ConnectionClosed, false)));
        assert_eq!(app.chat_ui.update_recovery.wait, UpdateWait::Held);
        assert!(app.chat_retry_blocked(card));

        // A daemon that answers with an error, or is known to be gone, no
        // longer vouches for the hold, so trying again is offered.
        for (error, daemon_missing) in [
            (ControlError::UnsupportedVersion { actual: 1 }, false),
            (ControlError::ConnectionClosed, true),
        ] {
            app.set_update_wait(UpdateWait::Held);
            assert!(app.chat_retry_blocked(card));
            drop(app.update_recovery_answered(failed(error, daemon_missing)));
            assert_eq!(app.chat_ui.update_recovery.wait, UpdateWait::Unconfirmed);
            assert!(!app.chat_retry_blocked(card));
        }
    }

    /// Only a device that could not be reached leaves its daemon's last
    /// answer standing, whether the connection or the question on it failed.
    #[test]
    fn only_an_unreached_device_keeps_its_daemons_last_answer() {
        let away = |error, daemon_missing, remote| {
            Unanswered::new(Refused::connecting(error, daemon_missing), remote).away
        };
        let io = || std::io::Error::from(std::io::ErrorKind::ConnectionReset);
        let transport: [fn(std::io::Error) -> ControlError; 4] = [
            ControlError::Connect,
            |error| ControlError::Frame(FrameError::Io(error)),
            |error| ControlError::ReplyTimeout {
                timeout: Duration::from_secs(1),
                error: FrameError::Io(error),
            },
            |_| ControlError::ConnectionClosed,
        ];
        for error in transport {
            assert!(away(error(io()), false, true), "{}", error(io()));
            assert!(!away(error(io()), true, true), "no daemon runs there");
            assert!(!away(error(io()), false, false), "this computer");
        }
        for error in [
            ControlError::UnsupportedVersion { actual: 1 },
            ControlError::Remote {
                code: crate::terminal::ipc::ProtocolErrorCode::InvalidRequest,
                message: "unknown request".into(),
                retryable: false,
            },
            ControlError::UnexpectedResponse {
                expected: "background service startup state",
                actual: "request acceptance",
            },
        ] {
            let reason = error.to_string();
            assert!(!away(error, false, true), "{reason}");
        }
    }

    /// A restore under way is followed closely; a device that can't be
    /// reached is not, even while its last answer still says restoring.
    #[test]
    fn an_unreached_device_is_asked_as_seldom_as_a_settled_daemon() {
        assert_eq!(
            ask_again_after(&Ok(StartupState::Restoring { awaiting: 1 })),
            WAITING_EVERY
        );
        for refused in [
            Refused::Unreached("the connection closed".into()),
            Refused::Answered("unsupported".into()),
        ] {
            assert_eq!(
                ask_again_after(&Err(Unanswered::new(refused, true))),
                SETTLED_EVERY
            );
        }
        assert_eq!(ask_again_after(&Ok(StartupState::Ready)), SETTLED_EVERY);
    }

    #[test]
    fn the_steps_for_ending_a_hold_name_the_device_the_window_shows() {
        assert_eq!(
            held_steps(Some("build-host")),
            "To get them back, let the chats and terminals that weren't reopened finish or close them, then run \"cagents daemon stop\" on build-host and reopen cagents here. That also closes any you started since."
        );
        assert_eq!(
            held_steps(None),
            "To get them back, let the chats and terminals that weren't reopened finish or close them, then run \"cagents daemon stop\" and reopen cagents. That also closes any you started since."
        );
    }
}
