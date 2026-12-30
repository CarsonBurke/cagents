//! Why something pressed in a chat pane did nothing.
//!
//! A chat that is opening, starting, closing or disconnected takes little of
//! what a person does in it. Each of those is answered at the composer, with
//! what didn't happen and what to do about it. What the app does by itself,
//! and what can be seen not to have happened, such as typing in a field that
//! stays empty, is not.

use super::*;

/// Why a chat takes nothing for now, as a note says it.
struct Refusal {
    /// What stood in the way, in the past tense where it passes by itself:
    /// the note may still be read once it has.
    why: Cow<'static, str>,
    /// What to do about it, where there is something.
    next: Option<Cow<'static, str>>,
}

impl Refusal {
    fn new(why: impl Into<Cow<'static, str>>, next: &'static str) -> Self {
        Self {
            why: why.into(),
            next: Some(next.into()),
        }
    }

    fn lasting(why: &'static str) -> Self {
        Self {
            why: why.into(),
            next: None,
        }
    }

    fn note(self, undone: &str) -> String {
        let Self { why, next } = self;
        match next {
            Some(next) => format!("{why}, so {undone}. {next}"),
            None => format!("{why}, so {undone}."),
        }
    }
}

const ONCE_READY: &str = "Try again once it's ready.";
/// Said of the account of a chat that has started, which it keeps.
pub(super) const ACCOUNT_STAYS: &str =
    "This chat's account can't be changed from here. To use another, start a new chat on it.";
/// Said of Stop pressed for scheduled work that has run or been stopped since.
pub(super) const NO_LONGER_SCHEDULED: &str = "That is no longer scheduled.";
const NOT_SENT: &str = "nothing was sent";
const NO_NEW_CHAT: &str = "no new chat was started";
const NOT_STARTED: &str = "it wasn't started";

impl Action {
    /// What pressing this didn't do when the chat takes nothing, to follow
    /// "so". `None` for what the app does by itself, and for a press that
    /// only puts something away or moves about.
    pub(super) fn undone(&self) -> Option<&'static str> {
        Some(match self {
            Self::Attach(_) | Self::Dropped(..) => "nothing was attached",
            Self::Paste(_) => "nothing was pasted",
            Self::Quote(..) | Self::QuoteWords(..) => "nothing was quoted",
            Self::Interrupt(_) => "nothing was stopped",
            Self::TakeBackQueued(..) | Self::TakeBackAllQueued(_) => "nothing was taken back",
            Self::RemoveQueued(..) | Self::RemoveWaitingWork(..) => "the message wasn't removed",
            Self::SendQueuedNow(_) | Self::SendQueueByKey(..) => {
                "the waiting messages weren't sent"
            }
            Self::Answer(_) | Self::RefuseRequest(..) | Self::AskForChangesWithDraft(_) => {
                "your answer wasn't sent"
            }
            Self::SendUnanswered(_)
            | Self::TryAgain(_)
            | Self::CheckAndContinue(_)
            | Self::AcceptSuggestion(..)
            | Self::RetryRefusedView(_)
            | Self::SendAgain(_) => NOT_SENT,
            Self::Reconnect(_) => "it didn't reconnect",
            Self::ResumeSaved(_)
            | Self::ResumeAfterSignIn(_)
            | Self::ReopenStopped(_)
            | Self::RecoverAccount(..) => NOT_STARTED,
            Self::StartFresh(_) => "no new chat was started",
            Self::Switch(_) => "it didn't move to a terminal",
            Self::BranchPicker(_, true) => "nothing was forked",
            Self::EditInNewChat(..) => NO_NEW_CHAT,
            Self::SignIn(..) => "the sign-in didn't start",
            Self::Command(_, command) => return command_undone(command),
            Self::NewChatOnAvailableAccount(_)
            | Self::MoveDraftToNewChat(_)
            | Self::RemoveAttachment(..)
            | Self::RemoveQuote(..)
            | Self::ComposerUndo(..)
            | Self::DiscardClosedDraft(..)
            | Self::AppendProviderDraft(_)
            | Self::RetryEarlierHistory(_)
            | Self::ChangeLimitWait(..)
            | Self::PermissionRetry(..)
            | Self::PermissionDismiss(..)
            | Self::PermissionBehavior(..)
            | Self::PermissionSetting(..)
            | Self::MakeDefault(..)
            | Self::RemoveDefault(..)
            | Self::PromptAnswering(..)
            | Self::ChooseProject(..)
            | Self::OpenProjectFolder(_)
            | Self::ChooseDevice(..)
            | Self::ConnectDevice(_)
            | Self::Choice(..)
            | Self::AccountPicker(_, true)
            | Self::ScopePicker(_, _, true)
            | Self::ModelPicker(_, true)
            | Self::PermissionPicker(_, true) => "nothing changed",
            _ => return None,
        })
    }

    /// Whether this asks for the start or connection a chat may already be
    /// making, which then answers it.
    fn asks_to_start(&self) -> bool {
        matches!(
            self,
            Self::Reconnect(_)
                | Self::ResumeSaved(_)
                | Self::ResumeAfterSignIn(_)
                | Self::RetryRefusedView(_)
                | Self::ReopenStopped(_)
                | Self::RecoverAccount(..)
                | Self::StartFresh(_)
        )
    }
}

/// What a `command` that couldn't be sent didn't do, to follow "so", or
/// `None` for one the app sends by itself.
fn command_undone(command: &Command) -> Option<&'static str> {
    Some(match command {
        Command::Prompt { .. } | Command::Slash { .. } | Command::SideQuestion(_) => NOT_SENT,
        Command::Interrupt => "nothing was stopped",
        Command::StopSubagent { .. } => "the subagent wasn't stopped",
        Command::StopScheduled(_) => "the schedule wasn't stopped",
        Command::RunMissed(_) => "nothing was run",
        Command::Answer { .. } | Command::RevisePlan { .. } => "your answer wasn't sent",
        Command::SetModel { .. } => "the model didn't change",
        Command::SetPermissionMode { .. } | Command::UpdatePermissionSettings { .. } => {
            "the permissions didn't change"
        }
        Command::SetFastMode { .. }
        | Command::SetInterruptMode { .. }
        | Command::DismissPermissionDenial { .. } => "nothing changed",
        Command::Compact => "nothing was compacted",
        Command::RemoveQueued { .. } => "that message stayed in the queue",
        Command::StartQueued { .. } | Command::SendQueuedNow => "the waiting messages weren't sent",
        Command::ListBranches | Command::Branch { .. } => "nothing was forked",
        Command::ResumeAfterLogin { .. }
        | Command::RefreshPermissions
        | Command::Refresh
        | Command::LoadEarlier
        | Command::LoadLater
        | Command::LoadFileChanges { .. }
        | Command::LoadFileChangePatches { .. }
        | Command::ReadTextCopy { .. }
        | Command::Seek { .. }
        | Command::ShowSchedule(_)
        | Command::RunScheduled { .. } => return None,
    })
}

/// What is said of a `command` nothing took, as its chat lost its connection
/// and isn't back in time. `None` for one the app sends by itself.
pub(super) fn not_taken(command: &Command) -> Option<String> {
    if matches!(command, Command::Prompt { .. } | Command::Slash { .. }) {
        return Some(draft_start::NOT_CONNECTED_NOT_SENT.to_owned());
    }
    let undone = command_undone(command)?;
    Some(Refusal::new("This chat lost its connection", "Try again once it's back.").note(undone))
}

/// What is said of a `command` that went over a connection since lost and may
/// have been carried out.
pub(super) fn untold(command: &Command) -> String {
    let done = match command {
        Command::Prompt { .. } | Command::Slash { .. } => "your message arrived",
        Command::Interrupt => "the turn was stopped",
        Command::Answer { .. } | Command::RevisePlan { .. } => "your answer arrived",
        Command::Compact => "the chat was compacted",
        Command::Branch { .. } => "the chat was forked",
        Command::StartQueued { .. } | Command::SendQueuedNow => "the waiting messages were sent",
        Command::SetModel { .. } => "the model changed",
        Command::SetPermissionMode { .. } | Command::UpdatePermissionSettings { .. } => {
            "the permissions changed"
        }
        _ => "what you asked for was done",
    };
    format!(
        "This chat lost its connection, so nobody can say whether {done}. Check before you try again."
    )
}

impl IdleResumeAction {
    /// [`command_undone`] of what waited for its chat to come back.
    pub(super) fn undone(&self) -> Option<&'static str> {
        match self {
            Self::Submit { .. } | Self::RetrySideQuestion => Some(NOT_SENT),
            // The picker reads them by itself in a chat that runs, but only a
            // press starts one for them.
            Self::Command(Command::RefreshPermissions) => {
                Some("the permission settings weren't loaded")
            }
            Self::Edit(_) => Some(NO_NEW_CHAT),
            Self::Command(command) => command_undone(command),
        }
    }
}

impl Runtime {
    /// What the composer says when the provider refused `choice` with
    /// `error`, which leaves the chat set as it was.
    pub(super) fn choice_refused(&self, choice: &commands::Choice, error: &str) -> String {
        let what = match choice {
            commands::Choice::PermissionMode(mode) => {
                // Refused as a turn had begun meanwhile.
                if let Some(refusal) = self.permission_mode_refusal(mode) {
                    return refusal;
                }
                "the permissions"
            }
            commands::Choice::Model { .. } => "the model",
        };
        self.setting_refused(what, error)
    }

    /// What the composer says when the provider refused to change `what` with
    /// `error`.
    pub(super) fn setting_refused(&self, what: &str, error: &str) -> String {
        let plain = chat::failure::internal_failure(self.session.launch.provider, error);
        if plain.is_some() {
            // This note has no Details to keep the report under.
            tracing::warn!(%error, "a chosen setting was refused");
        }
        let error = plain
            .as_ref()
            .map_or(error.trim_end(), |(summary, _)| summary.as_str());
        let stop = if error.ends_with(['.', '!', '?']) {
            ""
        } else {
            "."
        };
        format!("Couldn't change {what}: {error}{stop}")
    }
}

impl Cagents {
    /// Why `card`'s chat takes nothing at all now: it is opening, starting,
    /// closing, or this window no longer holds it.
    fn chat_takes_nothing(&self, card: CardId) -> Option<Refusal> {
        if self.chat_awaiting_admission(card) {
            return Some(match self.pending_pane(card) {
                pending_admission::PendingPane::Copy => {
                    Refusal::lasting("This is only a copy of an unsent message")
                }
                pending_admission::PendingPane::Fenced => {
                    Refusal::lasting("This window can't connect to this chat")
                }
                pending_admission::PendingPane::Waiting { .. } => {
                    Refusal::new("This chat was still opening", "Try again once it's open.")
                }
            });
        }
        if self.chat_closed_elsewhere(card) {
            return Some(Refusal::lasting("This chat was closed in another window"));
        }
        match self.card_state(card).map(|state| &state.existence) {
            Some(crate::model::Existence::Open) => {}
            Some(crate::model::Existence::Closing { .. }) => {
                return Some(Refusal::lasting("This chat is closing"));
            }
            Some(crate::model::Existence::Closed { .. }) | None => {
                return Some(Refusal::lasting("This chat is closed"));
            }
        }
        match self.chat_ui.phases.get(&card) {
            Some(Phase::Closing {
                restart: Some(_), ..
            }) => Some(Refusal::new("A new chat was still starting", ONCE_READY)),
            Some(Phase::Closing { .. }) => Some(Refusal::lasting("This chat is closing")),
            Some(Phase::Returning { .. }) => {
                Some(Refusal::lasting("This chat was opening in a terminal"))
            }
            Some(Phase::Starting(attempt)) if attempt.recovery.is_some() => Some(Refusal::new(
                "This chat was still moving to another account",
                ONCE_READY,
            )),
            _ if self.chat_start_pending(card) || self.waits_for_chat_return(card) => {
                Some(Refusal::new("This chat was still starting", ONCE_READY))
            }
            _ => None,
        }
    }

    /// Says at the composer why `action` did nothing in a chat that takes
    /// nothing now. A start asked for while one is under way is answered by
    /// that one, which the pane already shows.
    pub(super) fn say_chat_takes_nothing(&mut self, card: CardId, action: &Action) {
        if action.asks_to_start()
            && (self.chat_start_pending(card) || self.waits_for_chat_return(card))
            && !self.chat_awaiting_admission(card)
            && !self.chat_closed_elsewhere(card)
        {
            return;
        }
        if let Some(undone) = action.undone()
            && let Some(refusal) = self.chat_takes_nothing(card)
        {
            self.say_in_chat(card, refusal.note(undone));
        }
    }

    /// Says why Find has nothing to look through in a chat that isn't open.
    pub(super) fn say_chat_not_searched(&mut self, card: CardId) {
        if let Some(refusal) = self.chat_takes_nothing(card) {
            self.say_in_chat(card, refusal.note("there was nothing to search"));
        }
    }

    /// Why `command` can't go to `target`'s chat, in the order sending it
    /// finds out. `None` for one the app sends by itself, one that is
    /// already on its way, and one nothing stands in the way of.
    pub(super) fn command_refusal(&self, target: Target, command: &Command) -> Option<String> {
        let undone = command_undone(command)?;
        let runtime = self.chat_runtime(target)?;
        if runtime.commands.repeats(command) {
            return None;
        }
        if let Some(refusal) = self.chat_takes_nothing(target.card) {
            return Some(refusal.note(undone));
        }
        let provider = runtime.session.launch.provider.label();
        let way_back = |otherwise: &'static str| {
            let fresh = self.chat_offers_fresh_conversation(target.card);
            Some(
                runtime
                    .way_back("try again", fresh)
                    .map_or(Cow::Borrowed(otherwise), Cow::Owned),
            )
        };
        let connected = runtime
            .handle_for(command)
            .is_some_and(|handle| handle.is_connected());
        let refusal = if runtime.queued.is_some() {
            Refusal::new(
                "Your first message was still being sent",
                "Try again after it.",
            )
        } else if runtime.is_draft() {
            Refusal::new("This chat hasn't started", "Send a message first.")
        } else if runtime.snapshot.read_only_reason.is_some() {
            Refusal::lasting("This chat is read-only here")
        } else if runtime.disconnected || !connected {
            Refusal {
                why: "This chat isn't connected".into(),
                next: way_back("Try again once it is."),
            }
        } else if runtime.provider_stopped() {
            Refusal {
                why: format!("{provider} isn't running").into(),
                next: way_back("Start a new chat to go on."),
            }
        } else if let Command::Answer { request_id, .. } | Command::RevisePlan { request_id, .. } =
            command
            && !runtime
                .snapshot
                .requests
                .iter()
                .any(|request| &request.id == request_id)
        {
            return Some(format!(
                "{provider} no longer waits on that prompt. Nothing was answered. Read what it asks now."
            ));
        } else {
            return None;
        };
        Some(refusal.note(undone))
    }

    /// Sends `command`, which stops what is scheduled as `items`. Each says it
    /// is stopping, unless the command couldn't go.
    pub(super) fn send_schedule_stop(
        &mut self,
        target: Target,
        items: Vec<view::ScheduleStop>,
        command: Command,
    ) -> Task<Message> {
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        let sent = runtime.next_command;
        let before = runtime.schedule_stops.len();
        for item in items {
            if !runtime.schedule_stops.contains(&item) {
                runtime.schedule_stops.push(item);
            }
        }
        let task = self.chat_send(target, command, false);
        if let Some(runtime) = self.chat_runtime_mut(target)
            && runtime.next_command == sent
        {
            runtime.schedule_stops.truncate(before);
        }
        task
    }

    /// Says at the composer why `command` didn't go to `target`'s chat.
    pub(super) fn say_command_refused(&mut self, target: Target, command: &Command) {
        let Some(note) = self.command_refusal(target, command) else {
            return;
        };
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return;
        };
        if matches!(command, Command::RemoveQueued { .. }) {
            runtime.note_waiting_message(note);
        } else {
            runtime.note_attempt(note);
        }
    }

    /// Ends what waits for the start `attempted` to bring its chat's provider
    /// up, now that it won't, and says what that came to.
    pub(super) fn end_idle_resume(&mut self, attempted: Target) {
        // Another start may be under way already, which the queue waits for,
        // or the window brings the chat back by itself.
        let connecting = self.chat_opens_to_page(attempted.card)
            || self.chat_reconnects_quietly(attempted.card)
            || (self.start_carries_message(attempted.card)
                && self
                    .chat_ui
                    .attempt(attempted.card)
                    .is_none_or(|attempt| attempt.target != attempted));
        let runtime = match self.cards.get_mut(&attempted.card) {
            Some(CardRuntime::Chat(runtime)) => Some(runtime),
            _ => self.chat_ui.parked.get_mut(&attempted.card),
        };
        let Some(runtime) = runtime else {
            return;
        };
        let target = runtime.target;
        let returned = !connecting && runtime.return_unconnected_followups();
        let pending = runtime.take_idle_resume(attempted).or_else(|| {
            returned.then_some(IdleResumeAction::Submit {
                revision: runtime.revision,
                mode: PromptMode::Send,
            })
        });
        if let Some(pending) = pending {
            self.say_wake_refused(target, &pending);
        }
    }

    /// Ends what waits for the start `attempted`, whose answer was handled
    /// without its provider coming to its chat's pane and which isn't still
    /// being saved.
    pub(super) fn end_unstarted_idle_resume(&mut self, attempted: Target) {
        let starting = matches!(
            self.chat_ui.phases.get(&attempted.card),
            Some(Phase::Starting(attempt)) if attempt.target == attempted
        );
        if !starting && self.chat_runtime(attempted).is_none() {
            self.end_idle_resume(attempted);
        }
    }

    /// `card`'s pane says from now on that its chat is away. What waited for
    /// the chat's return goes with the attempt that is out, or not at all.
    pub(super) fn end_wait_for_return(&mut self, card: CardId) {
        let attempted = self.chat_ui.attempt(card).map(|attempt| attempt.target);
        let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&card) else {
            return;
        };
        let target = runtime.target;
        if attempted.is_none() && runtime.return_unconnected_followups() {
            let pending = IdleResumeAction::Submit {
                revision: runtime.revision,
                mode: PromptMode::Send,
            };
            self.say_wake_refused(target, &pending);
            return;
        }
        if let Some((waits_for @ None, _)) = &mut runtime.idle_resume {
            *waits_for = Some(attempted.unwrap_or(target));
            if attempted.is_none()
                && let Some(pending) = runtime.take_idle_resume(target)
            {
                self.say_wake_refused(target, &pending);
            }
        }
    }

    /// Says what `pending` came to when the chat it woke didn't start again,
    /// unless the start said why itself.
    pub(super) fn say_wake_refused(&mut self, target: Target, pending: &IdleResumeAction) {
        let connecting = self
            .chat_ui
            .deferred_pane_resumes
            .contains_key(&target.card);
        let Some(undone) = pending.undone() else {
            return;
        };
        let submits = matches!(pending, IdleResumeAction::Submit { .. });
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return;
        };
        if connecting {
            // It connects once its pane is saved, without what was asked.
            runtime.note_attempt(if submits {
                "This chat is still connecting. Send again once it's back; your message is kept."
                    .to_owned()
            } else {
                Refusal::new(
                    "This chat was still connecting",
                    "Try again once it's back.",
                )
                .note(undone)
            });
            runtime.composer_notes.declined = submits;
        } else if submits
            && (runtime.resume_failed
                || (runtime.disconnected
                    && runtime.connect == saved_view::Connect::Failed
                    && matches!(
                        runtime.rejoin,
                        reattach::Rejoin::Left | reattach::Rejoin::Lingering
                    )))
        {
            // The line that says it didn't start again says this too, and its
            // Retry sends the message.
            runtime.mark_unconnected_send();
        } else if runtime.composer_note().is_none() {
            runtime.note_attempt(if submits {
                draft_start::NOT_CONNECTED_NOT_SENT.to_owned()
            } else {
                Refusal::new("This chat isn't connected", "Try again once it is.").note(undone)
            });
            runtime.composer_notes.declined = submits;
        } else if submits {
            runtime.mark_unconnected_send();
        }
        if submits && !connecting {
            runtime.unsent_by_start = Some(runtime.revision);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{chat_runtime, live_app_for, publish, settle, visible_text, write};
    use super::*;

    fn note(app: &Cagents, card: CardId) -> &str {
        chat_runtime(app, card)
            .composer_note()
            .expect("the composer says why")
    }

    /// Everything pressed while a pane's chat is still opening is answered in
    /// the pane, which has no composer yet to say it at.
    #[test]
    fn a_pane_still_opening_says_why_nothing_happened() {
        let (mut app, card, target) = live_app_for(Provider::Claude, Some("opening"));
        app.chat_runtime_mut(target).unwrap().connection = Connection::AwaitingAdmission;
        for (action, said) in [
            (
                Action::Attach(target),
                "This chat was still opening, so nothing was attached. Try again once it's open.",
            ),
            (
                Action::StartFresh(card),
                "This chat was still opening, so no new chat was started. Try again once it's open.",
            ),
            (
                Action::Interrupt(target),
                "This chat was still opening, so nothing was stopped. Try again once it's open.",
            ),
        ] {
            let name = action.name();
            drop(app.handle_chat_ui(action));
            assert_eq!(note(&app, card), said, "{name}");
            assert!(chat_runtime(&app, card).commands.is_idle());
        }
        assert_eq!(app.workspace.focused(), Some(card));
        assert!(app.open_chat_find().is_some());
        assert!(chat_runtime(&app, card).find.is_none());
        let said = "This chat was still opening, so there was nothing to search. Try again once it's open.";
        assert_eq!(note(&app, card), said);
        assert!(
            visible_text(&app, card).iter().any(|text| text == said),
            "{:?}",
            visible_text(&app, card)
        );
    }

    /// A chat that is starting answers what was pressed, except another press
    /// of its start.
    #[test]
    fn a_starting_chat_answers_all_but_another_start() {
        let (mut app, card, target) = live_app_for(Provider::Claude, Some("starting"));
        app.chat_ui
            .phases
            .insert(card, Phase::SavingDraft { target });
        drop(app.handle_chat_ui(Action::Reconnect(target)));
        assert_eq!(chat_runtime(&app, card).composer_note(), None);
        drop(app.handle_chat_ui(Action::Scrolled(target, None, Default::default(), None)));
        assert_eq!(chat_runtime(&app, card).composer_note(), None);
        drop(app.handle_chat_ui(Action::Paste(target)));
        assert_eq!(
            note(&app, card),
            "This chat was still starting, so nothing was pasted. Try again once it's ready."
        );
    }

    /// A press that needs the agent says why it went nowhere, and one the app
    /// makes by itself says nothing.
    #[test]
    fn a_command_that_cannot_go_says_why() {
        let (mut app, card, target) = live_app_for(Provider::Claude, Some("away"));
        app.chat_runtime_mut(target).unwrap().set_disconnected(true);
        drop(app.chat_send(target, Command::Refresh, false));
        drop(app.chat_send(target, Command::RefreshPermissions, false));
        assert_eq!(chat_runtime(&app, card).composer_note(), None);
        drop(app.chat_send(target, Command::Compact, false));
        assert!(
            note(&app, card).starts_with("This chat isn't connected, so nothing was compacted. "),
            "{}",
            note(&app, card)
        );
        drop(app.chat_send(target, Command::StopSubagent { id: "one".into() }, false));
        assert!(note(&app, card).contains("so the subagent wasn't stopped. "));
        assert!(chat_runtime(&app, card).commands.is_idle());
    }

    /// An answer to a prompt the chat no longer shows isn't sent, and says so.
    #[test]
    fn an_answer_to_a_prompt_that_has_gone_is_not_sent() {
        let (mut app, card, target) = live_app_for(Provider::Codex, Some("answered"));
        let answer = Command::Answer {
            request_id: "gone".into(),
            action: "accept".into(),
            answers: Vec::new(),
        };
        drop(app.chat_send(target, answer, false));
        assert_eq!(
            note(&app, card),
            "Codex no longer waits on that prompt. Nothing was answered. Read what it asks now."
        );
        assert!(chat_runtime(&app, card).commands.is_idle());
    }

    /// Pressed again while the first is on its way, a command is not refused.
    #[test]
    fn a_command_already_on_its_way_is_not_refused() {
        let (mut app, card, target) = live_app_for(Provider::Claude, Some("twice"));
        for _ in 0..2 {
            let stop = Command::StopSubagent { id: "one".into() };
            drop(app.chat_send(target, stop, false));
        }
        let runtime = chat_runtime(&app, card);
        assert_eq!(runtime.commands.iter().count(), 1);
        assert_eq!(runtime.composer_note(), None);
    }

    /// Stop for scheduled work that couldn't be sent leaves it listed as
    /// scheduled, not as stopping.
    #[test]
    fn a_schedule_stop_that_could_not_go_is_not_shown_as_stopping() {
        let (mut app, card, target) = live_app_for(Provider::Claude, Some("scheduled"));
        app.chat_runtime_mut(target).unwrap().set_disconnected(true);
        drop(app.send_schedule_stop(target, vec![view::ScheduleStop::Wakeup], Command::Interrupt));
        let runtime = chat_runtime(&app, card);
        assert!(runtime.schedule_stops.is_empty());
        assert!(runtime.composer_note().is_some());
    }

    /// A turn that began as permissions were chosen has them refused. That is
    /// said where they were chosen, and isn't the chat's failure.
    #[test]
    fn a_refused_setting_is_a_note_and_an_unanswered_one_an_error() {
        let (mut app, card, target) = live_app_for(Provider::Codex, Some("racing"));
        let mode = || Command::SetPermissionMode {
            mode: "read-only".into(),
        };
        drop(app.chat_send(target, mode(), false));
        settle(
            &mut app,
            card,
            Err("Codex permissions can be changed only on an idle, writable thread".into()),
        );
        let runtime = chat_runtime(&app, card);
        assert!(runtime.error.is_none());
        assert!(note(&app, card).contains("permissions"));

        // cagents' own reason is said in plain words.
        drop(app.chat_send(target, mode(), false));
        settle(&mut app, card, Err("Chat command queue is full".into()));
        assert_eq!(
            note(&app, card),
            "Couldn't change the permissions: Codex is still busy with earlier requests, so this wasn't done."
        );

        drop(app.chat_send(target, mode(), false));
        settle(
            &mut app,
            card,
            Err(chat::failure::COMMAND_UNACKNOWLEDGED.into()),
        );
        assert_eq!(
            chat_runtime(&app, card).error.as_deref(),
            Some(chat::failure::COMMAND_UNACKNOWLEDGED)
        );
    }

    /// A rule refused while Claude was still starting stays as it was typed,
    /// and adding it again sends it again.
    #[test]
    fn a_refused_rule_stays_typed_and_can_be_added_again() {
        let (mut app, card, target) = live_app_for(Provider::Claude, Some("starting"));
        let rule = "Bash(npm test)";
        drop(app.handle_chat_ui(Action::PermissionRuleText(target, rule.into())));
        let add = || {
            Action::PermissionSetting(
                target,
                chat::PermissionSettingsUpdate::AddRule {
                    behavior: chat::PermissionBehavior::Deny,
                    rule: rule.into(),
                },
            )
        };
        for _ in 0..2 {
            drop(app.handle_chat_ui(add()));
            assert!(chat_runtime(&app, card).commands.awaiting_permissions());
            settle(&mut app, card, Err("Claude is still starting".into()));
            let runtime = chat_runtime(&app, card);
            assert!(!runtime.commands.awaiting_permissions());
            assert_eq!(runtime.permissions_form.rule, rule);
        }
    }

    /// Codex says nothing of a turn it was told to stop, so the chat does,
    /// from the press until that turn ends.
    #[test]
    fn a_stopped_turn_reads_as_stopping_until_it_ends() {
        use crate::agent::standing::Standing;
        let (mut app, card, target) = live_app_for(Provider::Codex, Some("stopping"));
        let handle = chat_runtime(&app, card).handle().unwrap().clone();
        // Only a chat on show keeps up with what its provider does.
        app.chat_runtime_mut(target)
            .unwrap()
            .set_visible(true)
            .unwrap();
        publish(&mut app, target, &handle, |snapshot| {
            snapshot.ready = true;
            snapshot.busy = true;
            snapshot.turn_generation = 4;
        });
        let status = |app: &Cagents| chat_runtime(app, card).conversation_status(false).1;
        assert_ne!(status(&app), chat::TURN_STOPPING);
        app.sidebar_state.set_card_activity(
            card,
            crate::agent::Activity::new(Provider::Codex, crate::agent::ActivityState::Working),
        );
        let standing = |app: &Cagents| app.card_agent(app.card_state(card).unwrap()).unwrap().1;
        assert_eq!(standing(&app), Standing::Working);
        drop(app.handle_chat_ui(Action::Interrupt(target)));
        assert_eq!(status(&app), chat::TURN_STOPPING);
        assert_eq!(standing(&app), Standing::Stopping, "as the pane says");
        let counted = |app: &mut Cagents| {
            app.refresh_sidebar_channels();
            app.sidebar_state.card_attention(card).description()
        };
        assert_eq!(counted(&mut app), "1 agent stopping", "as its row says");
        settle(&mut app, card, Ok(()));
        assert_eq!(status(&app), chat::TURN_STOPPING);
        assert_eq!(
            chat_runtime(&app, card)
                .closing_activity(false, None)
                .map(|(_, label)| label)
                .as_deref(),
            Some(chat::TURN_STOPPING)
        );
        publish(&mut app, target, &handle, |snapshot| {
            snapshot.turn_generation = 5;
        });
        assert_ne!(status(&app), chat::TURN_STOPPING);
        assert_eq!(counted(&mut app), "1 agent working");
        // An agent started again counts from the beginning, and its turn with
        // the same number was never told to stop.
        publish(&mut app, target, &handle, |snapshot| snapshot.busy = false);
        publish(&mut app, target, &handle, |snapshot| {
            snapshot.busy = true;
            snapshot.turn_generation = 4;
        });
        assert_ne!(status(&app), chat::TURN_STOPPING);
    }

    /// A turn that goes on past its Stop says so once, and what is left to
    /// try, until Stop is pressed again or the turn ends.
    #[test]
    fn a_stop_that_ends_nothing_says_so_and_what_is_left_to_try() {
        let (mut app, card, target) = live_app_for(Provider::Antigravity, Some("overdue"));
        let handle = chat_runtime(&app, card).handle().unwrap().clone();
        app.chat_runtime_mut(target)
            .unwrap()
            .set_visible(true)
            .unwrap();
        publish(&mut app, target, &handle, |snapshot| {
            snapshot.ready = true;
            snapshot.busy = true;
            snapshot.turn_generation = 4;
        });
        let press = |app: &mut Cagents| {
            drop(app.handle_chat_ui(Action::Interrupt(target)));
            chat_runtime(app, card).stop_pressed_at().unwrap()
        };
        let wait = |app: &mut Cagents, pressed| {
            drop(app.handle_chat_ui(Action::StopOverdue(target, pressed)));
        };
        let status = |app: &Cagents| chat_runtime(app, card).conversation_status(false).1;
        let ends = "Antigravity hasn't stopped yet · End chat in the tab's menu ends it";

        // While the Stop is on its way, pressing it again does nothing.
        let first = press(&mut app);
        assert_eq!(status(&app), chat::TURN_STOPPING);
        wait(&mut app, first);
        assert_eq!(status(&app), ends);
        settle(&mut app, card, Ok(()));
        let again =
            "Antigravity hasn't stopped yet · Press Stop again, or End chat in the tab's menu";
        assert_eq!(status(&app), again);
        assert_eq!(
            chat_runtime(&app, card)
                .closing_activity(false, None)
                .map(|(_, label)| label)
                .as_deref(),
            Some(again)
        );
        assert_eq!(
            chat_runtime(&app, card).own_conversation_status().1,
            chat::TURN_STOPPING
        );
        // A draft takes the button's place.
        app.chat_runtime_mut(target)
            .unwrap()
            .replace_draft(text_editor::Content::with_text("typed since"));
        assert_eq!(status(&app), again.replace("Press Stop", "Press Esc"));

        // Another Stop gets its own time, which the first one's end leaves be.
        let second = press(&mut app);
        settle(&mut app, card, Ok(()));
        assert_eq!(status(&app), chat::TURN_STOPPING);
        wait(&mut app, first);
        assert_eq!(status(&app), chat::TURN_STOPPING);
        wait(&mut app, second);
        assert_eq!(status(&app), ends);

        // Nothing of it outlasts the turn, whichever number the next has.
        publish(&mut app, target, &handle, |snapshot| snapshot.busy = false);
        assert!(!status(&app).contains("hasn't stopped"));
        wait(&mut app, second);
        publish(&mut app, target, &handle, |snapshot| snapshot.busy = true);
        assert!(!status(&app).contains("hasn't stopped"));
    }

    /// Claude Code is sent no Stop after one it accepted, so another is not
    /// suggested.
    #[test]
    fn a_stop_claude_accepted_offers_only_to_end_the_chat() {
        let (mut app, card, target) = live_app_for(Provider::Claude, Some("accepted"));
        let handle = chat_runtime(&app, card).handle().unwrap().clone();
        app.chat_runtime_mut(target)
            .unwrap()
            .set_visible(true)
            .unwrap();
        publish(&mut app, target, &handle, |snapshot| {
            snapshot.ready = true;
            snapshot.busy = true;
            snapshot.turn_generation = 4;
        });
        drop(app.handle_chat_ui(Action::Interrupt(target)));
        let pressed = chat_runtime(&app, card).stop_pressed_at().unwrap();
        settle(&mut app, card, Ok(()));
        publish(&mut app, target, &handle, |snapshot| {
            snapshot.detail = chat::TURN_STOPPING.into();
        });
        drop(app.handle_chat_ui(Action::StopOverdue(target, pressed)));
        assert_eq!(
            chat_runtime(&app, card).conversation_status(false).1,
            "Claude Code hasn't stopped yet · End chat in the tab's menu ends it"
        );
    }

    /// What was said of a waiting message is still there once more has been
    /// typed, until the next try or Dismiss.
    #[test]
    fn a_refused_take_back_outlasts_typing() {
        let (mut app, card, target) = live_app_for(Provider::Claude, Some("queue"));
        let gone = || Action::TakeBackQueued(target, Some(QueueEntry::Local(7)));
        let said = "That message has left the queue, so it can't be taken back.";
        drop(app.handle_chat_ui(gone()));
        assert_eq!(note(&app, card), said);
        write(&mut app, card, "and another thing");
        assert_eq!(note(&app, card), said);
        drop(app.handle_chat_ui(Action::DismissComposerNote(target)));
        assert_eq!(chat_runtime(&app, card).composer_note(), None);
        drop(app.handle_chat_ui(Action::RemoveQueued(target, QueueEntry::Local(7))));
        assert_eq!(
            note(&app, card),
            "That message has left the queue, so it can't be removed."
        );
    }

    /// Two states that hold together are both told, and one Dismiss puts both
    /// away rather than turning up the other.
    #[test]
    fn lasting_notes_are_told_together_and_put_away_together() {
        let (mut app, card, target) = live_app_for(Provider::Claude, Some("both"));
        write(&mut app, card, "a draft");
        let runtime = app.chat_runtime_mut(target).unwrap();
        runtime.note_standing(composer_note::Standing::Unshared, "It stays here.");
        runtime.renew_standing(composer_note::Standing::SendAgain, "Send it again.");
        assert_eq!(
            runtime.composer_note_lines().collect::<Vec<_>>(),
            ["Send it again.", "It stays here."]
        );
        let shown = visible_text(&app, card);
        for line in ["Send it again.", "It stays here."] {
            assert!(shown.iter().any(|text| text == line), "{shown:?}");
        }
        let runtime = app.chat_runtime_mut(target).unwrap();
        runtime.dismiss_composer_note();
        assert_eq!(runtime.composer_note(), None);
        // The same state said again doesn't come back; one that ends leaves
        // the other.
        runtime.note_standing(composer_note::Standing::Unshared, "It stays here.");
        assert_eq!(runtime.composer_note(), None);
        runtime.renew_standing(composer_note::Standing::Unshared, "It stays here.");
        runtime.renew_standing(composer_note::Standing::SendAgain, "Send it again.");
        runtime.end_standing(&composer_note::Standing::SendAgain);
        assert_eq!(runtime.composer_note(), Some("It stays here."));
    }

    /// Send now pressed as the chat changed under it says what is in the way.
    #[test]
    fn send_now_that_cannot_go_says_why() {
        let (mut app, card, target) = live_app_for(Provider::Claude, Some("now"));
        drop(app.handle_chat_ui(Action::SendQueuedNow(target)));
        assert_eq!(note(&app, card), "Nothing is waiting to be sent.");
        let handle = chat_runtime(&app, card).handle().unwrap().clone();
        publish(&mut app, target, &handle, |snapshot| {
            snapshot.queued_messages = vec![chat::QueuedMessage::new(
                "a".into(),
                "Then the docs.".into(),
            )];
        });
        app.chat_runtime_mut(target).unwrap().set_disconnected(true);
        drop(app.handle_chat_ui(Action::SendQueuedNow(target)));
        assert!(
            note(&app, card)
                .starts_with("This chat isn't connected, so the waiting messages weren't sent. "),
            "{}",
            note(&app, card)
        );
        assert!(chat_runtime(&app, card).commands.is_idle());
    }

    /// A drop that lands after its chat gave way to another is answered in
    /// the chat that is there.
    #[test]
    fn a_drop_on_a_chat_that_is_gone_says_nothing_was_attached() {
        let (mut app, card, target) = live_app_for(Provider::Claude, Some("dropped"));
        let gone = Target {
            generation: target.generation + 1,
            ..target
        };
        drop(app.handle_chat_ui(Action::Dropped(
            gone,
            file_drop::Payload::new(
                "text/uri-list".into(),
                b"file:///tmp/notes.txt\r\n".to_vec(),
            ),
        )));
        assert_eq!(
            note(&app, card),
            "That chat closed before the drop landed, so nothing was attached."
        );
        assert!(chat_runtime(&app, card).attachments.is_empty());
    }
}
