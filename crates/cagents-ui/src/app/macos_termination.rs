//! Platform-independent state machine coordinating macOS `applicationShouldTerminate:`
//! with the main window's save, confirmation, and cleanup lifecycle.
//!
//! When nothing needs to be asked, AppKit receives `TerminateLater`, the normal
//! window-close save and teardown run, and AppKit is answered with
//! `replyToApplicationShouldTerminate(true)` so Log Out, Restart, and Shut Down
//! proceed on the first request.
//!
//! When a question must be asked (unsaved edits, transient work, unsent changes,
//! an open close dialog, or a prepared update), AppKit receives
//! `TerminateCancel` immediately so it never enters its modal termination loop
//! that blocks window input. If a question or save failure is discovered only
//! after `TerminateLater` was returned, the pending request is cancelled with
//! `replyToApplicationShouldTerminate(false)` and the window is brought forward.

use std::sync::atomic::{AtomicU8, Ordering};

/// Whether the main window can close without asking the user a question.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(super) enum QuitReadiness {
    /// Nothing blocks closing: saving and cleanup can proceed without asking.
    CanClose = 0,
    /// Closing must ask a question or wait (unsaved work, open close dialog,
    /// or a prepared update).
    NeedsQuestion = 1,
    /// A window-close save or application exit is already in flight.
    ClosingOrExiting = 2,
}

impl QuitReadiness {
    const fn from_bits(bits: u8) -> Self {
        match bits {
            0 => Self::CanClose,
            1 => Self::NeedsQuestion,
            _ => Self::ClosingOrExiting,
        }
    }
}

/// Phase of a macOS `applicationShouldTerminate:` handoff.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(super) enum TerminationPhase {
    /// No AppKit `TerminateLater` reply is pending.
    Idle = 0,
    /// Returned `TerminateLater` and queued a close request for the UI;
    /// waiting for the UI to receive that request before enforcing the
    /// close-in-progress invariant.
    AwaitingCloseDispatch = 1,
    /// Returned `TerminateLater` and a window-close save or exit is expected
    /// to be in progress.
    AwaitingExit = 2,
    /// Final exit has started (`replyToApplicationShouldTerminate(true)` was
    /// scheduled or `iced::exit()` was requested).
    Finished = 3,
}

impl TerminationPhase {
    const fn from_bits(bits: u8) -> Self {
        match bits {
            0 => Self::Idle,
            1 => Self::AwaitingCloseDispatch,
            2 => Self::AwaitingExit,
            _ => Self::Finished,
        }
    }
}

/// What `applicationShouldTerminate:` should return and do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TerminateDecision {
    /// Return `TerminateNow` (no window left and not exiting, or already finished).
    Now,
    /// Return `TerminateLater` and dispatch a close request to the UI.
    LaterAndClose,
    /// Return `TerminateLater` and wait for the close/exit already in progress.
    LaterAndWait,
    /// Return `TerminateCancel`, bring the window forward, and ask it to close
    /// so the user sees and can answer the question.
    CancelAndPresent,
    /// Return `TerminateCancel` without changing pending state (re-entrant
    /// request while a `TerminateLater` reply is already pending).
    CancelOnly,
}

/// Action required after a top-level UI update settles.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PostUpdateAction {
    None,
    /// Reply `false` to the pending `TerminateLater` request and bring the
    /// window forward so the user can see and answer the dialog or error.
    CancelAndPresent,
}

/// How the process should end once exit cleanup and grace have completed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ExitAction {
    /// Schedule `replyToApplicationShouldTerminate(true)` so AppKit exits and
    /// allows logout, restart, or shutdown to continue.
    ReplyAllow,
    /// No AppKit termination is pending; exit through `iced::exit()`.
    ExitNormally,
    /// Final exit was already triggered; do nothing.
    AlreadyFinished,
}

/// Pure state machine for macOS application termination.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct TerminationMachine {
    readiness: QuitReadiness,
    phase: TerminationPhase,
}

impl TerminationMachine {
    pub(super) const fn new() -> Self {
        Self {
            readiness: QuitReadiness::CanClose,
            phase: TerminationPhase::Idle,
        }
    }

    const fn encode(self) -> u8 {
        (self.readiness as u8) | ((self.phase as u8) << 2)
    }

    const fn decode(bits: u8) -> Self {
        Self {
            readiness: QuitReadiness::from_bits(bits & 0b11),
            phase: TerminationPhase::from_bits((bits >> 2) & 0b11),
        }
    }

    /// Decides how `applicationShouldTerminate:` should answer given whether
    /// the main `NSWindow` is still alive.
    pub(super) fn on_terminate_request(&mut self, has_window: bool) -> TerminateDecision {
        match self.phase {
            TerminationPhase::Finished => TerminateDecision::Now,
            TerminationPhase::AwaitingCloseDispatch | TerminationPhase::AwaitingExit => {
                TerminateDecision::CancelOnly
            }
            TerminationPhase::Idle => match self.readiness {
                QuitReadiness::ClosingOrExiting => {
                    self.phase = TerminationPhase::AwaitingExit;
                    TerminateDecision::LaterAndWait
                }
                QuitReadiness::CanClose if has_window => {
                    self.phase = TerminationPhase::AwaitingCloseDispatch;
                    TerminateDecision::LaterAndClose
                }
                QuitReadiness::NeedsQuestion if has_window => TerminateDecision::CancelAndPresent,
                QuitReadiness::CanClose | QuitReadiness::NeedsQuestion => {
                    self.phase = TerminationPhase::Finished;
                    TerminateDecision::Now
                }
            },
        }
    }

    /// Reverts a pending close dispatch if delivering the quit request to the
    /// UI failed, so AppKit is never left waiting for a reply.
    pub(super) fn on_close_dispatch_failed(&mut self) {
        if self.phase == TerminationPhase::AwaitingCloseDispatch {
            self.phase = TerminationPhase::Idle;
        }
    }

    /// Notes that the UI has received the queued quit request.
    pub(super) fn on_quit_dispatched(&mut self) {
        if self.phase == TerminationPhase::AwaitingCloseDispatch {
            self.phase = TerminationPhase::AwaitingExit;
        }
    }

    /// Publishes the UI's latest [`QuitReadiness`] after a top-level update and
    /// cancels a pending `TerminateLater` if closing stopped to ask a question
    /// or could not proceed.
    pub(super) fn reconcile_after_update(&mut self, readiness: QuitReadiness) -> PostUpdateAction {
        self.readiness = readiness;
        if self.phase == TerminationPhase::AwaitingExit
            && readiness != QuitReadiness::ClosingOrExiting
        {
            self.phase = TerminationPhase::Idle;
            return PostUpdateAction::CancelAndPresent;
        }
        PostUpdateAction::None
    }

    /// Decides how to finish the process once window close, language-server
    /// reap, daemon handoffs, and flush grace have all completed.
    pub(super) fn on_exit_ready(&mut self) -> ExitAction {
        match self.phase {
            TerminationPhase::AwaitingCloseDispatch | TerminationPhase::AwaitingExit => {
                self.phase = TerminationPhase::Finished;
                ExitAction::ReplyAllow
            }
            TerminationPhase::Idle => {
                self.phase = TerminationPhase::Finished;
                ExitAction::ExitNormally
            }
            TerminationPhase::Finished => ExitAction::AlreadyFinished,
        }
    }
}

/// Lock-free atomic wrapper around [`TerminationMachine`].
pub(super) struct AtomicTermination {
    bits: AtomicU8,
}

impl AtomicTermination {
    pub(super) const fn new() -> Self {
        Self {
            bits: AtomicU8::new(TerminationMachine::new().encode()),
        }
    }

    fn update<R>(&self, transition: impl Fn(&mut TerminationMachine) -> R) -> R {
        let mut outcome = None;
        let _ = self
            .bits
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |bits| {
                let mut state = TerminationMachine::decode(bits);
                outcome = Some(transition(&mut state));
                Some(state.encode())
            });
        outcome.expect("fetch_update always runs at least once")
    }

    pub(super) fn on_terminate_request(&self, has_window: bool) -> TerminateDecision {
        self.update(|state| state.on_terminate_request(has_window))
    }

    pub(super) fn on_close_dispatch_failed(&self) {
        self.update(TerminationMachine::on_close_dispatch_failed);
    }

    pub(super) fn on_quit_dispatched(&self) {
        self.update(TerminationMachine::on_quit_dispatched);
    }

    pub(super) fn reconcile_after_update(&self, readiness: QuitReadiness) -> PostUpdateAction {
        self.update(|state| state.reconcile_after_update(readiness))
    }

    pub(super) fn on_exit_ready(&self) -> ExitAction {
        self.update(TerminationMachine::on_exit_ready)
    }

    #[cfg(test)]
    fn snapshot(&self) -> TerminationMachine {
        TerminationMachine::decode(self.bits.load(Ordering::Acquire))
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::window_close::{chat_window, close_save_reply};
    use super::super::tests::{context_inspector_test_app, insert_dirty_repository};
    use super::super::*;
    use super::*;

    #[test]
    fn clean_quit_defers_saves_and_replies_allow() {
        let termination = AtomicTermination::new();

        assert_eq!(
            termination.on_terminate_request(true),
            TerminateDecision::LaterAndClose
        );
        // An unrelated UI update before the queued quit arrives must not
        // prematurely cancel the pending TerminateLater.
        assert_eq!(
            termination.reconcile_after_update(QuitReadiness::CanClose),
            PostUpdateAction::None
        );

        termination.on_quit_dispatched();
        assert_eq!(
            termination.reconcile_after_update(QuitReadiness::ClosingOrExiting),
            PostUpdateAction::None
        );
        assert_eq!(termination.on_exit_ready(), ExitAction::ReplyAllow);
        // Duplicate exit completions do not reply twice.
        assert_eq!(termination.on_exit_ready(), ExitAction::AlreadyFinished);
    }

    #[test]
    fn quit_with_unsaved_work_cancels_immediately_without_pending_reply() {
        let termination = AtomicTermination::new();
        assert_eq!(
            termination.reconcile_after_update(QuitReadiness::NeedsQuestion),
            PostUpdateAction::None
        );

        assert_eq!(
            termination.on_terminate_request(true),
            TerminateDecision::CancelAndPresent
        );
        assert_eq!(termination.snapshot().phase, TerminationPhase::Idle);
        // When the close dialog later handles the dispatched quit, no
        // TerminateLater reply is pending, so no spurious false reply is sent.
        termination.on_quit_dispatched();
        assert_eq!(
            termination.reconcile_after_update(QuitReadiness::NeedsQuestion),
            PostUpdateAction::None
        );
        // If the user later closes cleanly via the dialog, normal exit runs.
        assert_eq!(
            termination.reconcile_after_update(QuitReadiness::ClosingOrExiting),
            PostUpdateAction::None
        );
        assert_eq!(termination.on_exit_ready(), ExitAction::ExitNormally);
    }

    #[test]
    fn save_failure_or_late_blocker_after_terminate_later_cancels_and_recovers() {
        let termination = AtomicTermination::new();
        assert_eq!(
            termination.on_terminate_request(true),
            TerminateDecision::LaterAndClose
        );
        termination.on_quit_dispatched();
        assert_eq!(
            termination.reconcile_after_update(QuitReadiness::ClosingOrExiting),
            PostUpdateAction::None
        );

        // Saving fails on disk and opens the error confirmation dialog.
        assert_eq!(
            termination.reconcile_after_update(QuitReadiness::NeedsQuestion),
            PostUpdateAction::CancelAndPresent
        );
        assert_eq!(termination.snapshot().phase, TerminationPhase::Idle);

        // Once the issue is resolved, a subsequent quit can proceed cleanly.
        assert_eq!(
            termination.reconcile_after_update(QuitReadiness::CanClose),
            PostUpdateAction::None
        );
        assert_eq!(
            termination.on_terminate_request(true),
            TerminateDecision::LaterAndClose
        );
        termination.on_quit_dispatched();
        assert_eq!(
            termination.reconcile_after_update(QuitReadiness::ClosingOrExiting),
            PostUpdateAction::None
        );
        assert_eq!(termination.on_exit_ready(), ExitAction::ReplyAllow);
    }

    #[test]
    fn aborted_close_after_terminate_later_cancels_instead_of_hanging() {
        let termination = AtomicTermination::new();
        assert_eq!(
            termination.on_terminate_request(true),
            TerminateDecision::LaterAndClose
        );
        termination.on_quit_dispatched();
        // Close aborted without starting a save or exit (still CanClose).
        assert_eq!(
            termination.reconcile_after_update(QuitReadiness::CanClose),
            PostUpdateAction::CancelAndPresent
        );
        assert_eq!(termination.snapshot().phase, TerminationPhase::Idle);
    }

    #[test]
    fn quit_with_no_window_terminates_now_unless_cleanup_is_in_flight() {
        let termination = AtomicTermination::new();
        assert_eq!(
            termination.on_terminate_request(false),
            TerminateDecision::Now
        );

        let needs_question = AtomicTermination::new();
        needs_question.reconcile_after_update(QuitReadiness::NeedsQuestion);
        assert_eq!(
            needs_question.on_terminate_request(false),
            TerminateDecision::Now
        );

        // Window already closed, language servers still reaping: wait and allow.
        let exiting = AtomicTermination::new();
        assert_eq!(
            exiting.reconcile_after_update(QuitReadiness::ClosingOrExiting),
            PostUpdateAction::None
        );
        assert_eq!(
            exiting.on_terminate_request(false),
            TerminateDecision::LaterAndWait
        );
        assert_eq!(exiting.on_exit_ready(), ExitAction::ReplyAllow);
    }

    #[test]
    fn quit_while_save_is_in_flight_waits_and_cancels_if_save_fails() {
        let termination = AtomicTermination::new();
        assert_eq!(
            termination.reconcile_after_update(QuitReadiness::ClosingOrExiting),
            PostUpdateAction::None
        );
        assert_eq!(
            termination.on_terminate_request(true),
            TerminateDecision::LaterAndWait
        );
        assert_eq!(
            termination.reconcile_after_update(QuitReadiness::NeedsQuestion),
            PostUpdateAction::CancelAndPresent
        );
        assert_eq!(termination.snapshot().phase, TerminationPhase::Idle);
    }

    #[test]
    fn repeated_quit_while_terminate_later_is_pending_preserves_pending_reply() {
        let termination = AtomicTermination::new();
        assert_eq!(
            termination.on_terminate_request(true),
            TerminateDecision::LaterAndClose
        );
        assert_eq!(
            termination.on_terminate_request(true),
            TerminateDecision::CancelOnly
        );
        assert_eq!(
            termination.snapshot().phase,
            TerminationPhase::AwaitingCloseDispatch
        );

        termination.on_quit_dispatched();
        assert_eq!(
            termination.on_terminate_request(true),
            TerminateDecision::CancelOnly
        );
        assert_eq!(termination.snapshot().phase, TerminationPhase::AwaitingExit);
        assert_eq!(termination.on_exit_ready(), ExitAction::ReplyAllow);
    }

    #[test]
    fn dispatch_failure_reverts_pending_state() {
        let termination = AtomicTermination::new();
        assert_eq!(
            termination.on_terminate_request(true),
            TerminateDecision::LaterAndClose
        );
        termination.on_close_dispatch_failed();
        assert_eq!(termination.snapshot().phase, TerminationPhase::Idle);
        assert_eq!(termination.on_exit_ready(), ExitAction::ExitNormally);
    }

    #[test]
    fn normal_window_close_exits_without_appkit_reply_and_late_quit_terminates_now() {
        let termination = AtomicTermination::new();
        assert_eq!(
            termination.reconcile_after_update(QuitReadiness::ClosingOrExiting),
            PostUpdateAction::None
        );
        assert_eq!(termination.on_exit_ready(), ExitAction::ExitNormally);
        assert_eq!(
            termination.on_terminate_request(false),
            TerminateDecision::Now
        );
        assert_eq!(
            termination.on_terminate_request(true),
            TerminateDecision::Now
        );
    }

    #[test]
    fn encoding_round_trips_every_state_combination() {
        for readiness in [
            QuitReadiness::CanClose,
            QuitReadiness::NeedsQuestion,
            QuitReadiness::ClosingOrExiting,
        ] {
            for phase in [
                TerminationPhase::Idle,
                TerminationPhase::AwaitingCloseDispatch,
                TerminationPhase::AwaitingExit,
                TerminationPhase::Finished,
            ] {
                let state = TerminationMachine { readiness, phase };
                assert_eq!(TerminationMachine::decode(state.encode()), state);
            }
        }
    }

    #[tokio::test]
    async fn clean_cagents_quit_saves_reaps_and_allows_macos_termination() {
        let (mut app, window, _card, _directory) = chat_window();
        let termination = AtomicTermination::new();
        assert_eq!(app.quit_readiness(), QuitReadiness::CanClose);
        assert_eq!(
            termination.reconcile_after_update(app.quit_readiness()),
            PostUpdateAction::None
        );

        assert_eq!(
            termination.on_terminate_request(app.core.main_window_id().is_some()),
            TerminateDecision::LaterAndClose
        );
        termination.on_quit_dispatched();
        let save_task = app.handle_macos_quit_request();
        assert_eq!(app.quit_readiness(), QuitReadiness::ClosingOrExiting);
        assert_eq!(
            termination.reconcile_after_update(app.quit_readiness()),
            PostUpdateAction::None
        );

        let saved = close_save_reply(save_task).await;
        drop(app.update(saved));
        assert!(app.window_exit.exit.is_some());
        assert_eq!(app.quit_readiness(), QuitReadiness::ClosingOrExiting);
        assert_eq!(
            termination.reconcile_after_update(app.quit_readiness()),
            PostUpdateAction::None
        );

        drop(app.update(Message::WindowClosed(window)));
        drop(app.update(Message::LanguageServersReaped));
        assert!(app.window_exit.exit.unwrap().is_complete());
        assert!(app.window_exit.exit_finishing);
        assert_eq!(termination.on_exit_ready(), ExitAction::ReplyAllow);
    }

    #[tokio::test]
    async fn cagents_save_failure_cancels_pending_macos_termination() {
        let (mut app, window, card, _directory) = chat_window();
        let CardKind::Chat(chat) = &mut app.card_state_mut(card).unwrap().kind else {
            panic!("chat card");
        };
        chat.id = TerminalId::new();

        let termination = AtomicTermination::new();
        assert_eq!(app.quit_readiness(), QuitReadiness::CanClose);
        assert_eq!(
            termination.on_terminate_request(true),
            TerminateDecision::LaterAndClose
        );
        termination.on_quit_dispatched();
        let save_task = app.handle_macos_quit_request();
        assert_eq!(app.quit_readiness(), QuitReadiness::ClosingOrExiting);
        assert_eq!(
            termination.reconcile_after_update(app.quit_readiness()),
            PostUpdateAction::None
        );

        let refusal = close_save_reply(save_task).await;
        drop(app.update(refusal));
        assert_eq!(app.dialogs.transient_work_close, Some(window));
        assert!(app.dialogs.close_save_error.is_some());
        assert_eq!(app.quit_readiness(), QuitReadiness::NeedsQuestion);
        assert_eq!(
            termination.reconcile_after_update(app.quit_readiness()),
            PostUpdateAction::CancelAndPresent
        );
    }

    #[test]
    fn cagents_unsaved_editor_and_draft_report_needs_question() {
        let mut app = context_inspector_test_app(true);
        let card = app.workspace.focused().unwrap();
        let window = window::Id::unique();
        app.core.set_main_window_id(Some(window));
        assert_eq!(app.quit_readiness(), QuitReadiness::CanClose);

        // Dirty editor requires confirmation.
        insert_dirty_repository(&mut app, card);
        assert_eq!(app.quit_readiness(), QuitReadiness::NeedsQuestion);

        let termination = AtomicTermination::new();
        assert_eq!(
            termination.reconcile_after_update(app.quit_readiness()),
            PostUpdateAction::None
        );
        assert_eq!(
            termination.on_terminate_request(true),
            TerminateDecision::CancelAndPresent
        );
        drop(app.handle_macos_quit_request());
        assert!(app.dialogs.dirty_repository_close.is_some());
        assert_eq!(app.quit_readiness(), QuitReadiness::NeedsQuestion);

        // Unsaved draft requires confirmation.
        let mut drafted = context_inspector_test_app(false);
        drafted.core.set_main_window_id(Some(window::Id::unique()));
        assert_eq!(drafted.quit_readiness(), QuitReadiness::CanClose);
        drafted
            .automation_ui
            .update(crate::automation_ui::Action::New);
        drafted
            .automation_ui
            .update(crate::automation_ui::Action::Field(
                crate::automation_ui::Field::Name,
                "Unsaved draft".into(),
            ));
        assert_eq!(drafted.quit_readiness(), QuitReadiness::NeedsQuestion);

        // Prepared update also blocks clean quit.
        let mut updating = context_inspector_test_app(false);
        updating.core.set_main_window_id(Some(window::Id::unique()));
        assert_eq!(updating.quit_readiness(), QuitReadiness::CanClose);
        updating.window_exit.begin_update_prepare();
        assert_eq!(updating.quit_readiness(), QuitReadiness::NeedsQuestion);
    }

    #[test]
    fn cagents_quit_during_reap_waits_even_after_window_closed() {
        let mut app = context_inspector_test_app(false);
        let window = window::Id::unique();
        app.core.set_main_window_id(Some(window));
        let termination = AtomicTermination::new();

        drop(app.commit_application_exit(None));
        assert_eq!(app.core.main_window_id(), None);
        assert_eq!(app.quit_readiness(), QuitReadiness::ClosingOrExiting);
        assert_eq!(
            termination.reconcile_after_update(app.quit_readiness()),
            PostUpdateAction::None
        );

        assert_eq!(
            termination.on_terminate_request(false),
            TerminateDecision::LaterAndWait
        );
        drop(app.update(Message::WindowClosed(window)));
        drop(app.update(Message::LanguageServersReaped));
        assert!(app.window_exit.exit.unwrap().is_complete());
        assert_eq!(termination.on_exit_ready(), ExitAction::ReplyAllow);
    }

    #[tokio::test]
    async fn advance_exit_schedules_finish_once_and_ignores_incomplete_finish() {
        use iced::futures::StreamExt;

        async fn effects(
            task: Task<Message>,
        ) -> Vec<iced::runtime::Action<cosmic::Action<Message>>> {
            match iced::runtime::task::into_stream(task) {
                Some(stream) => {
                    tokio::time::timeout(Duration::from_secs(2), stream.collect::<Vec<_>>())
                        .await
                        .expect("exit effects should settle")
                }
                None => Vec::new(),
            }
        }

        let mut app = context_inspector_test_app(false);
        let window = window::Id::unique();
        app.core.set_main_window_id(Some(window));

        // Before an exit completes, FinishApplicationExit is a no-op.
        let early = effects(app.update(Message::FinishApplicationExit)).await;
        assert!(
            !early
                .iter()
                .any(|effect| matches!(effect, iced::runtime::Action::Exit))
        );

        drop(app.commit_application_exit(None));
        drop(app.update(Message::WindowClosed(window)));
        assert!(!app.window_exit.exit_finishing);

        let finishing = effects(app.update(Message::LanguageServersReaped)).await;
        assert!(app.window_exit.exit_finishing);
        assert!(finishing.iter().any(|effect| {
            matches!(
                effect,
                iced::runtime::Action::Output(cosmic::Action::App(Message::FinishApplicationExit))
            )
        }));

        // A late duplicate completion does not schedule a second finish.
        let duplicate = effects(app.update(Message::ExitDaemonRequestsTimedOut)).await;
        assert!(!duplicate.iter().any(|effect| {
            matches!(
                effect,
                iced::runtime::Action::Output(cosmic::Action::App(Message::FinishApplicationExit))
            )
        }));

        #[cfg(not(target_os = "macos"))]
        {
            let final_effects = effects(app.update(Message::FinishApplicationExit)).await;
            assert!(
                final_effects
                    .iter()
                    .any(|effect| matches!(effect, iced::runtime::Action::Exit))
            );
        }
    }
}
