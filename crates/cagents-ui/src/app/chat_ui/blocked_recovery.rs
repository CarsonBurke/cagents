//! Recovery from a permanent refusal, without retrying the refused source.
use super::*;

pub(in crate::app) const HEADLINE: &str = "This chat didn’t open.";
pub(super) const DRAFT_HEADLINE: &str = "This chat couldn't start.";
pub(in crate::app) const REPLACED_ELSEWHERE: &str =
    "Another window started a new chat in this tab. The earlier chat is still in History.";
/// The same, of a conversation that was never recorded.
pub(in crate::app) const UNRECORDED_REPLACED_ELSEWHERE: &str =
    "Another window started a new chat in this tab. The earlier chat wasn't saved.";
pub(in crate::app) const REPLACED_KEEPS_MESSAGE: &str = "Your unsent message is kept.";
pub(super) const REPLACED_CONVERSATION: &str =
    "This tab now shows a different chat. Look in History for the earlier one.";
pub(super) const DRAFT_GUIDANCE: &str = "Your message is kept. Copy it into a new chat, or see Details for why this one couldn't start.";
pub(super) const FRESH_EXPLANATION: &str = "Starts a new chat in this tab, keeping any unsent message; closing the tab discards it. The old chat isn't deleted, but this tab stops pointing at it.";
/// What Start a new chat does to a conversation the update stopped before it
/// was recorded: nothing else leads back to what its tab still shows.
pub(super) const UNRECORDED_FRESH_TRADEOFF: &str = "The new chat takes this one's place in the tab, so copy anything you need from it first. Any unsent message is kept.";
/// [`FRESH_EXPLANATION`]'s choice where trying the old chat again comes first.
pub(super) const RETRY_OR_FRESH: &str =
    "Try again, or start a new chat, which won't know this conversation.";
pub(super) const UNNAMED_AGENT_HEADLINE: &str = "This agent's chat can't be reopened";
pub(super) const UNNAMED_AGENT_BODY: &str =
    "cagents lost track of this chat when its background service stopped. Nothing new was started.";
/// Why a new conversation for a pane on another device is not recorded:
/// its draft goes to the window's registry, which is the primary device's.
const LOCAL_DRAFT_ELSEWHERE: &str =
    "A new chat can't start here for a pane on another computer yet.";

/// Why nothing was started for a chat whose last agent may still run.
/// `unsent`: a message waits for it.
pub(super) fn unproven_headline(provider: Provider, unsent: bool) -> String {
    let outcome = if unsent {
        "your message wasn't sent"
    } else {
        "it wasn't started again"
    };
    format!(
        "{} may still be running here, so {outcome}.",
        provider.label()
    )
}
/// Only name the control that checks again when another check can help in
/// this boot. A chat on a different computer needs that computer restarted.
pub(super) fn unproven_guidance(again: Option<&str>, fresh: bool, computer: &str) -> String {
    let fresh = if fresh {
        ", or start a new chat, which won't know this conversation"
    } else {
        ""
    };
    match again {
        None => format!("Restart {computer} to continue this chat{fresh}."),
        Some(again) if computer == crate::app::device_refusals::THIS_COMPUTER => {
            format!("{again} once it has ended{fresh}.")
        }
        Some(again) => format!("{again} once it has ended on {computer}{fresh}."),
    }
}

/// Where a pane's new draft is recorded: the window's registry, which is
/// the primary's. A pane on any other device, connected or not, is refused
/// with [`LOCAL_DRAFT_ELSEWHERE`] rather than recorded on the wrong one.
fn fresh_draft_endpoint(
    endpoint: crate::app::device_keys::PaneEndpoint,
) -> Result<crate::device::DeviceEndpoint, String> {
    let primary = crate::device::registry().primary();
    match endpoint {
        Ok(endpoint) if endpoint == primary => Ok(endpoint),
        _ => Err(LOCAL_DRAFT_ELSEWHERE.to_owned()),
    }
}
/// [`UNNAMED_AGENT_BODY`] once the daemon has found the agent's processes
/// still running; nothing else may claim it runs.
pub(super) const UNNAMED_AGENT_RUNNING_BODY: &str = "cagents lost track of this chat when its background service stopped. The agent is still running. Nothing new was started.";
pub(super) const UNNAMED_AGENT_CLOSE: &str = "Close";
pub(super) const UNNAMED_AGENT_RUNNING_CLOSE: &str = "Close and end agent";
pub(super) const UNNAMED_AGENT_STILL_RUNS: &str =
    "The agent is still running, so this tab stays open. Try again.";
pub(super) const UNNAMED_AGENT_TERMINAL: &str =
    "This agent's chat can't be reopened, so there is nothing to open in a terminal.";
pub(super) const UNNAMED_AGENT_UNSENT: &str = "Closing also discards your unsent message:";
pub(super) const UNNAMED_AGENT_UNSENT_ATTACHMENTS: &str =
    "Closing also discards your unsent message and its attachments.";
pub(super) const UNSENDABLE_UNTIL_RESTART: Unsendable = Unsendable {
    placeholder: "Messages can be sent once this chat reopens",
};
pub(super) const UNSENDABLE_UNTIL_REOPENED: Unsendable = Unsendable {
    placeholder: "Press Try again to send a message",
};
pub(super) const UNSENDABLE_UNTIL_PROJECT_REOPENED: Unsendable = Unsendable {
    placeholder: "Reopen the project to send a message",
};
pub(super) const UNSENDABLE_UNTIL_FRESH: Unsendable = Unsendable {
    placeholder: "Start a new chat to send a message",
};
pub(super) const UNSENDABLE: Unsendable = Unsendable {
    placeholder: "This chat can't take new messages",
};

pub(super) struct PendingFreshStart {
    pub(super) registry: uuid::Uuid,
    operation: uuid::Uuid,
    pub(super) draft: chat::Session,
}

#[cfg(test)]
impl PendingFreshStart {
    pub(super) fn for_test(registry: uuid::Uuid, draft: chat::Session) -> Self {
        Self {
            registry,
            operation: uuid::Uuid::new_v4(),
            draft,
        }
    }
}

/// Why a refused conversation's composer sends nothing, in its empty field;
/// Enter and Send say it at the composer too (see `Runtime::send_refusal`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Unsendable {
    pub(super) placeholder: &'static str,
}
pub(super) const CLOSE_GUIDANCE: &str =
    "Details say why. Closing this tab discards any unsent message; the chat itself isn't deleted.";
pub(in crate::app) const UPDATE_HEADLINE: &str = "This chat hasn't reopened since the update.";
pub(super) const UPDATE_DRAFT_HEADLINE: &str = "This chat didn't start during the update.";
pub(in crate::app) const STOPPED_HEADLINE: &str = "This chat stopped after the update.";
pub(in crate::app) const REOPEN_LABEL: &str = CommonAction::TryAgain.label();
const PROJECT_CLOSED_HEADLINE: &str = "This agent's project is closed.";
const PROJECT_CLOSED_GUIDANCE: &str =
    "Reopen the project to continue this chat here. Your unsent message is kept.";
const REOPEN_PROJECT_LABEL: &str = "Reopen project";
const DAEMON_LOST_HEADLINE: &str = "This chat stopped when cagents disconnected.";

/// When a permanently refused saved conversation can come back, as far as
/// the daemon's typed refusal says. Nothing here promises Resume conversation
/// in the new tab (+) menu: it asks the daemon to prepare the same saved
/// conversation, or starts the same saved launch, so it meets the same
/// refusal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::app) enum Reopen {
    /// No later step is known to reopen it; the reason is under Details.
    Unproven,
    /// The daemon wouldn't let this window join the chat, which may well run
    /// there. Asking again only joins it, so no second agent starts.
    NotAttached,
    /// The daemon can check again when the process has ended. Daemons
    /// before protocol 334 also say this when only a new boot can help.
    RecheckOwner,
    /// A new boot proves the conversation's earlier process gone, and this
    /// card's own restore then prepares it again.
    AfterRestart,
    /// An open agent's conversation whose provider never named it: nothing
    /// can reopen it, and starting over here would give up the agent's card,
    /// so Close, which ends the agent, is the only way on.
    UnnamedAgent,
    /// The daemon is still restoring what an update carried over, or holds
    /// that restore for recovery. Nothing is wrong with this conversation:
    /// the card reopens it, or lets its message be sent, once the daemon says
    /// its startup recovery has finished (see `update_recovery`).
    UpdateRecovery,
    /// The update's restore stopped this conversation after its restart
    /// failed. Restoring it again only attaches, which meets the same
    /// refusal; the reader's Reopen conversation starts it again.
    UpdateStopped,
    /// The former daemon ran this provider directly. Reopen checks for the
    /// exact current owner before trying to start it on the saved conversation.
    DaemonLost,
    /// An open agent works in a project closed since, which its pane outlives
    /// when another project's channel shows it. The daemon starts an agent
    /// only in an open project, so the reader's Reopen project opens it and
    /// repeats the start that was refused.
    ProjectClosed(chat::Intent),
}

impl Reopen {
    /// The permanent refusals; `None` for every recovery that has an action.
    pub(in crate::app) fn of(recovery: chat::Recovery) -> Option<Self> {
        match recovery {
            chat::Recovery::Blocked => Some(Self::Unproven),
            chat::Recovery::RecheckOwner => Some(Self::RecheckOwner),
            chat::Recovery::AfterRestart => Some(Self::AfterRestart),
            chat::Recovery::UpdateRecovery => Some(Self::UpdateRecovery),
            chat::Recovery::UpdateStopped => Some(Self::UpdateStopped),
            chat::Recovery::DaemonLost => Some(Self::DaemonLost),
            chat::Recovery::Account(_)
            | chat::Recovery::Retry
            | chat::Recovery::Busy
            | chat::Recovery::Unresponsive
            | chat::Recovery::Unreached
            | chat::Recovery::DaemonStopped
            | chat::Recovery::NotAdmitted
            | chat::Recovery::AccountSwitchSourceClosed
            | chat::Recovery::TerminalHandoffSourceClosed
            | chat::Recovery::Capacity
            | chat::Recovery::Fresh => None,
        }
    }

    pub(in crate::app) fn headline(self, provider: Provider) -> std::borrow::Cow<'static, str> {
        match self {
            Self::Unproven | Self::NotAttached => HEADLINE,
            Self::RecheckOwner | Self::AfterRestart => {
                return unproven_headline(provider, false).into();
            }
            Self::UnnamedAgent => UNNAMED_AGENT_HEADLINE,
            Self::UpdateRecovery => UPDATE_HEADLINE,
            Self::UpdateStopped => STOPPED_HEADLINE,
            Self::DaemonLost => DAEMON_LOST_HEADLINE,
            Self::ProjectClosed(_) => PROJECT_CLOSED_HEADLINE,
        }
        .into()
    }

    /// The headline over a first message this refusal kept.
    pub(super) fn draft_headline(self) -> &'static str {
        match self {
            Self::Unproven
            | Self::NotAttached
            | Self::RecheckOwner
            | Self::AfterRestart
            | Self::UpdateStopped
            | Self::DaemonLost
            | Self::ProjectClosed(_) => DRAFT_HEADLINE,
            Self::UpdateRecovery => UPDATE_DRAFT_HEADLINE,
            Self::UnnamedAgent => UNNAMED_AGENT_HEADLINE,
        }
    }

    /// The caption under a refusal: for a saved conversation, with the
    /// explanation of Start a new conversation when this card offers it,
    /// and for a first message (`draft`), what became of it. `wait` is what
    /// the daemon last said about its update restore, and `computer` what the
    /// window calls the one the chat ran on.
    pub(super) fn guidance(
        self,
        fresh: bool,
        draft: bool,
        wait: UpdateWait,
        computer: &str,
    ) -> String {
        match (self, fresh) {
            (Self::UpdateRecovery, _) => wait.guidance(draft),
            (Self::UnnamedAgent, _) => UNNAMED_AGENT_BODY.to_owned(),
            _ if draft => DRAFT_GUIDANCE.to_owned(),
            // The headline says it all, and Retry is beside it. A chat that
            // couldn't be joined has a card of its own (see
            // `Runtime::connection_failed_card`).
            (Self::UpdateStopped | Self::DaemonLost | Self::NotAttached, _) => String::new(),
            (Self::ProjectClosed(_), _) => PROJECT_CLOSED_GUIDANCE.to_owned(),
            (Self::Unproven, true) => FRESH_EXPLANATION.to_owned(),
            (Self::Unproven, false) => CLOSE_GUIDANCE.to_owned(),
            (Self::RecheckOwner, _) => {
                unproven_guidance(Some(CommonAction::TryAgain.label()), fresh, computer)
            }
            (Self::AfterRestart, _) => unproven_guidance(None, fresh, computer),
        }
    }

    /// Why the composer of a conversation refused this way sends nothing.
    /// `fresh`: the card offers Start a new conversation, which takes the
    /// draft along.
    pub(super) fn unsendable(self, fresh: bool) -> Unsendable {
        match (self, fresh) {
            // It comes back by itself once the update's restore finishes.
            (Self::UpdateRecovery, _) | (Self::RecheckOwner | Self::AfterRestart, false) => {
                UNSENDABLE_UNTIL_RESTART
            }
            (Self::UpdateStopped | Self::DaemonLost | Self::NotAttached, _) => {
                UNSENDABLE_UNTIL_REOPENED
            }
            (Self::ProjectClosed(_), _) => UNSENDABLE_UNTIL_PROJECT_REOPENED,
            (Self::Unproven | Self::RecheckOwner | Self::AfterRestart, true) => {
                UNSENDABLE_UNTIL_FRESH
            }
            // Its pane shows no message box, only why it can't reopen and
            // Close; this names the case should a draft ever be drawn.
            (Self::Unproven, false) | (Self::UnnamedAgent, _) => UNSENDABLE,
        }
    }

    /// Both refusals leave the old conversation in its own pane. A fresh
    /// chat opens beside it without closing an agent that may still run.
    pub(super) fn agent_may_still_run(self) -> bool {
        matches!(self, Self::RecheckOwner | Self::AfterRestart)
    }

    /// Whether doing nothing is the way back. No button is then emphasized
    /// as the next step, since each of them gives that way up.
    pub(in crate::app) fn waits(self) -> bool {
        matches!(self, Self::UpdateRecovery)
    }

    /// Whether this card may give up its conversation for a new one. A
    /// conversation waiting on the update comes back by itself; a new one
    /// in its place would only lose this tab's way back to it.
    pub(super) fn offers_fresh(self) -> bool {
        !matches!(
            self,
            Self::UpdateRecovery
                | Self::UpdateStopped
                | Self::DaemonLost
                | Self::NotAttached
                | Self::ProjectClosed(_)
        )
    }

    /// Whether the reader's Reopen conversation is the way back from this
    /// window: a start of the saved conversation, which the refused restore
    /// would not make. A restart of this computer ends this window, so
    /// retrying after restart is only actionable for another computer.
    pub(in crate::app) fn reopens_from(self, elsewhere: bool) -> bool {
        match self {
            Self::AfterRestart => elsewhere,
            _ => self.reopen_intent().is_some(),
        }
    }

    /// Whether a message reopens it, as nothing else stands in its way, or
    /// may not by then. A process can end, or another computer can restart
    /// while this window stays open; this computer's own restart ends this
    /// window.
    pub(super) fn reopens_on_send_from(self, elsewhere: bool) -> bool {
        match self {
            Self::UpdateStopped | Self::DaemonLost | Self::NotAttached | Self::RecheckOwner => true,
            Self::AfterRestart => elsewhere,
            _ => false,
        }
    }

    /// What the button that reopens it is called.
    pub(in crate::app) fn reopen_label(self) -> &'static str {
        match self {
            Self::ProjectClosed(_) => REOPEN_PROJECT_LABEL,
            Self::AfterRestart => "Try again after restart",
            _ => REOPEN_LABEL,
        }
    }

    fn reopen_intent(self) -> Option<chat::Intent> {
        match self {
            Self::UpdateStopped => Some(chat::Intent::Start),
            Self::NotAttached => Some(chat::Intent::RestoreExisting),
            Self::DaemonLost | Self::RecheckOwner | Self::AfterRestart => {
                Some(chat::Intent::RetryStart)
            }
            Self::ProjectClosed(refused) => Some(refused),
            _ => None,
        }
    }
}

/// What reopening `session` asks for `intent` with. One whose helper ended is
/// only ever resumed: the daemon proves that the helper is gone, and there is
/// no earlier start of it to repeat.
fn asked_of(session: &chat::Session, intent: chat::Intent) -> chat::Intent {
    match intent {
        chat::Intent::RetryStart if session.native_continuity.is_retained_actor() => {
            chat::Intent::Resume
        }
        intent => intent,
    }
}

/// A start refused before a chat runtime exists, kept with the exact source
/// it refused so a replacement never inherits its diagnostics.
#[derive(Clone, Debug)]
pub(in crate::app) struct BlockedStart {
    pub(in crate::app) source: chat::Session,
    pub(in crate::app) reopen: Reopen,
    /// For [`Reopen::UnnamedAgent`], whether its agent is known to run.
    pub(in crate::app) liveness: Liveness,
}

/// What the daemon last proved still runs for an unreachable agent's
/// conversation. Nothing is known until it answers, and then only what it
/// proved, so the card never claims an agent runs on the strength of its
/// open record alone.
#[derive(Clone, Debug, Default)]
pub(in crate::app) struct Liveness {
    /// The processes proved to be the conversation's, which "Close and end
    /// agent" ends: exactly those the card claimed, never one found since.
    pub(in crate::app) running: Vec<crate::terminal::ipc::ProcessStart>,
    /// Ending them is under way.
    pub(in crate::app) ending: bool,
    /// Why ending them failed, until the next attempt.
    pub(in crate::app) end_error: Option<String>,
}

/// What an unreachable agent's card says, and what its Close is called.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::app) struct UnnamedAgentCopy {
    pub(in crate::app) body: &'static str,
    pub(in crate::app) close: &'static str,
    pub(in crate::app) close_name: &'static str,
}

impl UnnamedAgentCopy {
    fn of(running: bool) -> Self {
        if running {
            Self {
                body: UNNAMED_AGENT_RUNNING_BODY,
                close: UNNAMED_AGENT_RUNNING_CLOSE,
                close_name: "Close this tab and end its agent",
            }
        } else {
            Self {
                body: UNNAMED_AGENT_BODY,
                close: UNNAMED_AGENT_CLOSE,
                close_name: "Close this tab",
            }
        }
    }
}

/// What the closed project `repository` is, which closing it forgot, from an
/// agent of it working in `directory`. A project is known by its Git
/// directory, which can be a bare repository with its worktrees inside, or by
/// its own folder when it isn't a repository.
pub(super) fn closed_project_kind(
    repository: &Path,
    directory: &Path,
) -> crate::model::ProjectKind {
    let git = repository.file_name().is_some_and(|name| name == ".git")
        || repository
            .extension()
            .is_some_and(|extension| extension == "git")
        || !directory.starts_with(repository)
        // Another device's files can't be read from here.
        || (!crate::device::is_remote() && repository.join("HEAD").is_file());
    if git {
        crate::model::ProjectKind::Git
    } else {
        crate::model::ProjectKind::Folder
    }
}

impl Cagents {
    pub(in crate::app) fn blocked_draft_discard(&self, card: CardId) -> Option<TerminalId> {
        let Some(CardRuntime::Chat(runtime)) = self.cards.get(&card) else {
            return None;
        };
        // Every blocked surface says the draft is kept, so closing the card
        // asks before discarding it. A close that discards it keeps nothing
        // for a reopened card (see `kept_draft`).
        (runtime.start_blocked.is_some()
            && (!runtime.composer.text().trim().is_empty()
                || !runtime.attachments.is_empty()
                || !runtime.history.set_aside().is_empty()))
        .then_some(runtime.session.id)
    }

    /// Failed-card diagnostics are authorized by the same exact source as the
    /// refusal. A stale Details or Copy press cannot expose a replacement.
    pub(in crate::app) fn blocked_failure(&self, card: CardId) -> Option<&BlockedStart> {
        self.chat_ui.blocked_starts.get(&card).filter(|blocked| {
            matches!(self.cards.get(&card), Some(CardRuntime::Failed(_)))
                && self.card_state(card).is_some_and(|state| {
                    matches!(&state.kind, CardKind::Chat(current) if *current == blocked.source)
                })
        })
    }

    /// The title and sentence of a pane the daemon refused only because it
    /// is still reopening conversations after an update: a wait under way,
    /// which ends by itself, rather than a failure (#3478).
    pub(in crate::app) fn update_restore_wait(
        &self,
        card: CardId,
    ) -> Option<(&'static str, &'static str)> {
        (self.chat_ui.update_recovery.wait == UpdateWait::Restoring
            && self
                .blocked_failure(card)
                .is_some_and(|blocked| blocked.reopen == Reopen::UpdateRecovery))
        .then_some((
            super::update_recovery::RESTORING_TITLE,
            "This chat reopens here when that finishes.",
        ))
    }

    pub(in crate::app) fn chat_start_diagnostics(&self, card: CardId) -> Element<'_, Message> {
        let Some(source) = self.blocked_details_source(card) else {
            return iced::widget::Space::new().into();
        };
        let open = self.chat_ui.blocked_details.get(&card) == Some(source);
        let mut rows = vec![
            widget::row::with_children(vec![
                crate::ui_controls::button::quiet(if open { "Hide details" } else { "Details" })
                    .on_press(action(Action::ToggleBlockedDetails(
                        card,
                        Box::new(source.clone()),
                    )))
                    .into(),
                crate::ui_controls::icon_button(Icon::Copy, "Copy details")
                    .on_press(action(Action::CopyBlockedDetails(
                        card,
                        Box::new(source.clone()),
                    )))
                    .into(),
            ])
            .spacing(space::S)
            .align_y(Alignment::Center)
            .into(),
        ];
        if open && let Some(details) = self.blocked_details_text(card) {
            rows.push(
                widget::container(design::scrolled(widget::selectable_text(details)))
                    .max_height(240)
                    .into(),
            );
        }
        widget::column::with_children(rows).spacing(space::S).into()
    }

    /// What a card without a chat runtime says of the refusal that blocks it.
    pub(in crate::app) fn blocked_failure_headline(
        &self,
        card: CardId,
    ) -> Option<std::borrow::Cow<'static, str>> {
        self.blocked_failure(card)
            .map(|blocked| blocked.reopen.headline(blocked.source.launch.provider))
    }

    /// What the window calls the computer `card` runs on.
    fn card_computer(&self, card: CardId) -> String {
        crate::app::device_refusals::computer_name(self.card_device(card))
    }

    pub(in crate::app) fn blocked_failure_guidance(&self, card: CardId) -> Option<String> {
        self.blocked_failure(card).map(|blocked| {
            blocked.reopen.guidance(
                self.chat_offers_fresh_conversation(card),
                false,
                self.chat_ui.update_recovery.wait,
                &self.card_computer(card),
            )
        })
    }

    /// The open agent's conversation this card can't reach again
    /// ([`Reopen::UnnamedAgent`]), while the card still names it, whether the
    /// card kept its chat runtime or only the failure.
    pub(in crate::app) fn unnamed_agent(&self, card: CardId) -> Option<&BlockedStart> {
        let blocked = self
            .chat_ui
            .blocked_starts
            .get(&card)
            .filter(|blocked| blocked.reopen == Reopen::UnnamedAgent)?;
        let current = matches!(
            self.card_state(card).map(|state| &state.kind),
            Some(CardKind::Chat(current)) if *current == blocked.source
        );
        let shown = match self.cards.get(&card) {
            Some(CardRuntime::Failed(_)) => true,
            Some(CardRuntime::Chat(runtime)) => runtime.start_blocked == Some(Reopen::UnnamedAgent),
            _ => false,
        };
        (current && shown).then_some(blocked)
    }

    pub(in crate::app) fn missing_transcript_diagnostic(
        &self,
        card: CardId,
    ) -> Option<(&chat::Session, &str)> {
        let CardKind::Chat(current) = &self.card_state(card)?.kind else {
            return None;
        };
        let (source, message) = match self.cards.get(&card)? {
            CardRuntime::Failed(crate::app::terminal_failure::Failure::ChatStart {
                source,
                message,
            }) => (source.as_ref(), message.as_str()),
            CardRuntime::Chat(runtime) => (&runtime.session, runtime.error.as_deref()?),
            _ => return None,
        };
        if source != current || source.launch.provider != Provider::Claude {
            return None;
        }
        chat::failure::missing_claude_transcript_details(message).map(|details| (source, details))
    }

    /// The refusal whose Details a press may show or copy: a press for a
    /// conversation the card no longer names reveals nothing.
    pub(in crate::app) fn blocked_details_source(&self, card: CardId) -> Option<&chat::Session> {
        self.blocked_failure(card)
            .or_else(|| self.unnamed_agent(card))
            .map(|blocked| &blocked.source)
            .or_else(|| {
                self.missing_transcript_diagnostic(card)
                    .map(|(source, _)| source)
            })
    }

    pub(in crate::app) fn blocked_details_text(&self, card: CardId) -> Option<&str> {
        if let Some((_, details)) = self.missing_transcript_diagnostic(card) {
            return Some(details);
        }
        self.blocked_details_source(card)?;
        match self.cards.get(&card)? {
            CardRuntime::Failed(failure) => Some(failure.message()),
            CardRuntime::Chat(runtime) => runtime.error.as_deref(),
            _ => None,
        }
    }

    /// What the unreachable agent's card says, which claims the agent still
    /// runs only once the daemon has proved it.
    pub(in crate::app) fn unnamed_agent_copy(&self, card: CardId) -> Option<UnnamedAgentCopy> {
        Some(UnnamedAgentCopy::of(
            !self.unnamed_agent(card)?.liveness.running.is_empty(),
        ))
    }

    /// Asks the daemon whether the unreachable agent's processes still run,
    /// which only it can see, so the card can say so (see
    /// [`BlockedStart::running`]). Asked when the start is refused and again
    /// each time the card is shown.
    pub(in crate::app) fn ask_unnamed_agent_running(
        &self,
        card: CardId,
        session: chat::Session,
    ) -> Task<Message> {
        let endpoint = self.card_endpoint(card);
        cosmic::task::future(async move {
            let asked = session.clone();
            let census = tokio::task::spawn_blocking(move || {
                // A device that isn't connected is asked nothing.
                let endpoint = endpoint.map_err(|away| away.to_string())?;
                super::close_refusal::lost_processes(endpoint, asked, Vec::new())
            })
            .await
            .map_err(|error| error.to_string())
            .and_then(|result| result);
            let running = match census {
                Ok(processes) => proved(&processes),
                // Unknown, so the card claims nothing.
                Err(error) => {
                    tracing::debug!(%error, "could not learn whether an unreachable agent still runs");
                    Vec::new()
                }
            };
            Message::ChatUi(Action::UnnamedAgentRunning(
                card,
                Box::new(session),
                running,
            ))
        })
    }

    /// Records the daemon's answer for the conversation it was asked about;
    /// one the card no longer names changes nothing, nor does one that
    /// arrives while its processes are being ended.
    pub(super) fn record_unnamed_agent_running(
        &mut self,
        card: CardId,
        session: &chat::Session,
        running: Vec<crate::terminal::ipc::ProcessStart>,
    ) {
        if let Some(liveness) = self.unnamed_agent_liveness(card, session)
            && !liveness.ending
        {
            liveness.running = running;
        }
    }

    fn unnamed_agent_liveness(
        &mut self,
        card: CardId,
        session: &chat::Session,
    ) -> Option<&mut Liveness> {
        self.chat_ui
            .blocked_starts
            .get_mut(&card)
            .filter(|blocked| blocked.reopen == Reopen::UnnamedAgent && blocked.source == *session)
            .map(|blocked| &mut blocked.liveness)
    }

    /// "Close and end agent", once any question its close asks is answered:
    /// ends the processes the card said still run, then closes it, so the
    /// label is true. `None` when it claimed none, and the close goes on.
    pub(super) fn end_unnamed_agent_before_close(&mut self, card: CardId) -> Option<Task<Message>> {
        let endpoint = self.card_endpoint(card);
        let session = self.unnamed_agent(card)?.source.clone();
        let liveness = self.unnamed_agent_liveness(card, &session)?;
        if liveness.ending {
            return Some(Task::none());
        }
        if liveness.running.is_empty() {
            return None;
        }
        liveness.ending = true;
        liveness.end_error = None;
        let chosen = liveness.running.clone();
        Some(cosmic::task::future(async move {
            let asked = session.clone();
            let result = tokio::task::spawn_blocking(move || {
                let endpoint = endpoint.map_err(|away| away.to_string())?;
                super::close_refusal::lost_processes(endpoint, asked, chosen)
            })
            .await
            .map_err(|error| error.to_string())
            .and_then(|result| result);
            Message::ChatUi(Action::UnnamedAgentEnded(card, Box::new(session), result))
        }))
    }

    /// Closes the card once what it ended is gone; otherwise says why and
    /// what still runs, for another try.
    pub(super) fn unnamed_agent_ended(
        &mut self,
        card: CardId,
        session: &chat::Session,
        result: Result<Vec<crate::terminal::ipc::LostProcess>, String>,
    ) -> Task<Message> {
        if self
            .unnamed_agent(card)
            .is_none_or(|blocked| blocked.source != *session)
        {
            return Task::none();
        }
        let Some(liveness) = self.unnamed_agent_liveness(card, session) else {
            return Task::none();
        };
        liveness.ending = false;
        match result {
            Ok(remaining) => {
                liveness.running = proved(&remaining);
                if liveness.running.is_empty() {
                    // Its questions were answered before the agent was ended.
                    return self.begin_chat_close(card);
                }
                liveness.end_error = Some(UNNAMED_AGENT_STILL_RUNS.to_owned());
            }
            Err(error) => liveness.end_error = Some(error),
        }
        // The card stays, so nothing holds its removal for another try.
        self.abandon_removal(card);
        Task::none()
    }

    /// An agent's card whose conversation can't be reached again is done:
    /// one centred state says so and offers only the Close that ends the
    /// agent. No composer stands under it, since nothing typed could be sent.
    pub(in crate::app) fn unnamed_agent_view(&self, card: CardId) -> Option<Element<'_, Message>> {
        let source = &self.unnamed_agent(card)?.source;
        let copy = self.unnamed_agent_copy(card)?;
        let liveness = &self.unnamed_agent(card)?.liveness;
        let closing =
            self.terminal_close_in_progress(card) || self.chat_close_owned(card) || liveness.ending;
        let mut rows: Vec<Element<'_, Message>> = vec![
            widget::row::with_children(vec![
                widget::icon(Icon::Warning.handle())
                    .size(design::STATUS_ICON_SIZE)
                    .class(cosmic::theme::Svg::Custom(std::rc::Rc::new(|theme| {
                        iced::widget::svg::Style {
                            color: Some(design::warning_color(theme)),
                        }
                    })))
                    .into(),
                design::title(UNNAMED_AGENT_HEADLINE).into(),
            ])
            .align_y(Alignment::Center)
            .spacing(space::S)
            .into(),
            widget::selectable_text(copy.body)
                .wrapping(iced::widget::text::Wrapping::Word)
                .width(Length::Fill)
                .into(),
        ];
        // Closing discards what the card kept unsent, so it is shown, and can
        // be copied, before the button that discards it.
        if let Some(CardRuntime::Chat(runtime)) = self.cards.get(&card) {
            let text = runtime.unsent_drafts_text();
            if !text.trim().is_empty() {
                rows.push(
                    widget::column::with_children(vec![
                        design::caption(UNNAMED_AGENT_UNSENT).into(),
                        widget::container(widget::scrollable(
                            widget::container(
                                widget::selectable_text(text.clone())
                                    .wrapping(iced::widget::text::Wrapping::Word)
                                    .width(Length::Fill),
                            )
                            .padding([space::S, space::M])
                            .class(design::transparent()),
                        ))
                        .class(design::surface(
                            Some(design::sunken),
                            [design::RADIUS_M; 4],
                            false,
                        ))
                        .max_height(160)
                        .width(Length::Fill)
                        .into(),
                        crate::ui_controls::button::quiet("Copy message")
                            .on_press(action(Action::CopyBlockedDraft(
                                card,
                                Box::new(source.clone()),
                            )))
                            .into(),
                    ])
                    .spacing(space::S)
                    .into(),
                );
            } else if !runtime.attachments.is_empty() {
                rows.push(design::caption(UNNAMED_AGENT_UNSENT_ATTACHMENTS).into());
            }
        }
        rows.push(
            crate::ui_controls::button::primary(copy.close)
                .instead(
                    if liveness.ending {
                        "Ending agent…"
                    } else {
                        "Checking…"
                    },
                    closing,
                )
                .id(crate::app::card_control_id(card, "failed.close"))
                .name(copy.close_name)
                .on_press_maybe((!closing).then_some(Message::EndCard(card)))
                .into(),
        );
        if let Some(error) = &liveness.end_error {
            rows.push(
                widget::selectable_text(error.clone())
                    .focus_stop(true)
                    .wrapping(iced::widget::text::Wrapping::Word)
                    .width(Length::Fill)
                    .into(),
            );
        }
        // A Close the daemon refused says why under the button that asked,
        // with what still holds it and the way to end that.
        if let Some(CardRuntime::Chat(runtime)) = self.cards.get(&card)
            && let Some(refusal) = runtime.close_refusal_view()
        {
            rows.push(refusal);
        }
        let open = self.chat_ui.blocked_details.get(&card) == Some(source);
        let mut details = vec![disclosure::row(
            if open { "Hide details" } else { "Details" }.to_owned(),
            format!(
                "{} technical details for why this chat can't be reopened",
                if open { "Hide" } else { "Show" }
            ),
            Icon::Info,
            None,
            None,
            Some(open),
            Some(Action::ToggleBlockedDetails(card, Box::new(source.clone()))),
        )];
        if open {
            if let Some(text) = self.blocked_details_text(card) {
                details.push(
                    widget::selectable_text(text.to_owned())
                        .wrapping(iced::widget::text::Wrapping::Word)
                        .width(Length::Fill)
                        .into(),
                );
            }
            details.push(
                crate::ui_controls::icon_button(Icon::Copy, "Copy details")
                    .on_press(action(Action::CopyBlockedDetails(
                        card,
                        Box::new(source.clone()),
                    )))
                    .into(),
            );
        }
        rows.push(
            widget::column::with_children(details)
                .spacing(space::S)
                .into(),
        );
        Some(
            widget::container(crate::app::notices::pane_card(
                widget::column::with_children(rows).spacing(space::L),
                crate::app::notices::FAILED_SURFACE_MAX_WIDTH,
            ))
            .center(Length::Fill)
            .into(),
        )
    }

    /// Explicitly reopen the saved conversation without sending its draft.
    /// This also lifts the startup restore's attach-only rule for the pane.
    pub(super) fn reopen_stopped(&mut self, card: CardId) -> Task<Message> {
        if self.workspace_holds_chat_start(card) || self.chat_start_pending(card) {
            return Task::none();
        }
        let fresh_available = self.chat_offers_fresh_conversation(card);
        if let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&card) {
            if runtime
                .start_blocked
                .and_then(Reopen::reopen_intent)
                .is_none()
            {
                return Task::none();
            }
            if let Some(refusal) = runtime.reconnect_attachment_refusal() {
                runtime.note_attempt(refusal);
                return Task::none();
            }
            if runtime.command_holds_reopen(fresh_available, false) {
                return Task::none();
            }
        }
        if let Some(repository) = self.blocked_by_closed_project(card) {
            self.reopen_agent_project(card, repository);
            return Task::none();
        }
        if let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&card) {
            let Some(intent) = runtime.start_blocked.and_then(Reopen::reopen_intent) else {
                return Task::none();
            };
            runtime.release_start_block();
            runtime.connect.ask();
            let session = runtime.return_session();
            let intent = asked_of(&session, intent);
            return self.start_chat(card, session, intent, None, false);
        }
        let Some(intent) = self
            .blocked_failure(card)
            .and_then(|blocked| Some(asked_of(&blocked.source, blocked.reopen.reopen_intent()?)))
        else {
            return Task::none();
        };
        self.chat_ui.blocked_starts.remove(&card);
        self.retry_card_as(card, Some(intent))
    }

    /// The closed project that keeps `card`'s agent from starting.
    fn blocked_by_closed_project(&self, card: CardId) -> Option<PathBuf> {
        let (reopen, source) = match self.cards.get(&card) {
            Some(CardRuntime::Chat(runtime)) => (runtime.start_blocked?, &runtime.session),
            _ => {
                let blocked = self.blocked_failure(card)?;
                (blocked.reopen, &blocked.source)
            }
        };
        matches!(reopen, Reopen::ProjectClosed(_))
            .then(|| self.closed_agent_project(card, source))
            .flatten()
    }

    /// Opens the project `card`'s agent works in again, in every window. The
    /// agent starts once the registry holds the project (see
    /// [`Self::settle_agent_project_reopens`]).
    fn reopen_agent_project(&mut self, card: CardId, repository: PathBuf) {
        let Some(agent) = self
            .chat_return_session(card)
            .and_then(|source| self.open_agent(card, &source))
        else {
            return;
        };
        let directory = agent.spec.target.directory.clone();
        self.reopen_closed_project_for_card(card, repository, &directory);
    }

    /// Reopens `repository` for any agent pane (chat or terminal) refused
    /// because its working project is closed, and queues `card` to restart
    /// once the registry holds the project again.
    pub(in crate::app) fn reopen_closed_project_for_card(
        &mut self,
        card: CardId,
        repository: PathBuf,
        directory: &Path,
    ) {
        if self.refuse_workspace_write() {
            return;
        }
        if self.agent_project_reopening(&repository) {
            self.chat_ui.agent_project_reopens.insert(card, repository);
            return;
        }
        if self.project_ui.removing.contains_key(&repository)
            || self
                .project_ui
                .closing
                .values()
                .any(|closing| *closing == repository)
        {
            self.status = Some(TransientNotice::warning(
                Raised::Asked,
                "Wait for this project to finish closing before reopening it.",
            ));
            return;
        }
        let kind = closed_project_kind(&repository, directory);
        let name = crate::workspace_model::repository_display_name(&repository, None);
        let observed = self
            .project_close_observations()
            .get(&repository)
            .copied()
            .flatten();
        let shown = self.status.take();
        if self.publish_picked_project(repository.clone(), name, kind, observed, None) {
            self.status = shown;
            self.chat_ui.agent_project_reopens.insert(card, repository);
        } else {
            // It may have said why itself.
            self.status.get_or_insert_with(|| {
                TransientNotice::warning(Raised::Asked, "Couldn't reopen the project. Try again.")
            });
        }
    }

    pub(in crate::app) fn agent_project_reopening(&self, repository: &Path) -> bool {
        self.project_ui.published_reopens.contains_key(repository)
            || self.project_ui.is_reopening(repository)
    }

    /// Starts the agents whose project the registry holds again. One whose
    /// reopen was refused keeps its button and waits for nothing more.
    pub(in crate::app) fn settle_agent_project_reopens(&mut self) -> Task<Message> {
        if self.window_exit.exit.is_some() {
            self.chat_ui.agent_project_reopens.clear();
        }
        if self.chat_ui.agent_project_reopens.is_empty() || self.workspace_write_held() {
            return Task::none();
        }
        let mut starts = Vec::new();
        for (card, repository) in std::mem::take(&mut self.chat_ui.agent_project_reopens) {
            if self.workspace_model.project(&repository).is_some() {
                if matches!(
                    self.card_state(card).map(|state| &state.kind),
                    Some(CardKind::Terminal(_))
                ) {
                    starts.push(self.retry_card(card));
                } else {
                    starts.push(self.reopen_stopped(card));
                }
            } else if self.agent_project_reopening(&repository) {
                self.chat_ui.agent_project_reopens.insert(card, repository);
            }
        }
        Task::batch(starts)
    }

    pub(in crate::app) fn fresh_conversation_waits_for_registry(&self, card: CardId) -> bool {
        // Before the first snapshot, a scoped pane may already belong to
        // a shared view. Wait to learn that before retiring its conversation.
        self.shared_registry_connecting() && !self.pane_is_private(card)
    }

    pub(super) fn begin_fresh_conversation(&mut self, card: CardId) -> Task<Message> {
        if self.workspace_holds_chat_start(card) || !self.chat_offers_fresh_conversation(card) {
            return Task::none();
        }
        if self.fresh_conversation_waits_for_registry(card) {
            self.say_in_chat(card, WORKSPACE_HOLDS_START);
            return Task::none();
        }
        // The draft Fresh keeps must be complete: its button is disabled
        // until a pending send, paste or attachment settles.
        if let Some(CardRuntime::Chat(runtime)) = self.cards.get(&card)
            && (!runtime.commands.is_idle()
                || runtime.choosing_attachments()
                || runtime.attachment_inserts.count() > 0)
        {
            return Task::none();
        }
        let Some(CardKind::Chat(requested)) = self.card_state(card).map(|state| &state.kind) else {
            return Task::none();
        };
        let requested = requested.clone();
        if self
            .chat_return_session(card)
            .is_some_and(|source| self.chat_runs_as_open_agent(card, &source))
        {
            return self.start_beside_agent(card);
        }
        // The runtime may have learned the provider identity since the saved
        // descriptor was published. Close that exact owner, and separately
        // guard the canonical descriptor against replacement during cleanup.
        let Some(source) = self.chat_return_session(card) else {
            return Task::none();
        };
        let Some(replacement) = source.fresh_start() else {
            return Task::none();
        };
        self.chat_ui.deferred_pane_resumes.remove(&card);
        self.clear_close_refusal(card);
        let target = self.chat_ui.next_target(card);
        self.chat_ui.phases.insert(
            card,
            Phase::Closing {
                target,
                restart: Some(replacement),
            },
        );
        let endpoint = self.card_close_endpoint(card);
        cosmic::task::future(async move {
            let closing = source.clone();
            let result = tokio::task::spawn_blocking(move || {
                close_fresh_conversation(endpoint, None, Some(closing))
            })
            .await
            .map_err(|error| error.to_string())
            .and_then(|result| result);
            action(Action::FreshCloseFinished(
                target,
                Box::new(source),
                Box::new(requested),
                result,
            ))
        })
    }

    /// Whether `card` was refused because its last process may still run.
    pub(super) fn agent_may_still_run(&self, card: CardId) -> bool {
        let refused = match self.cards.get(&card) {
            Some(CardRuntime::Chat(runtime)) => runtime.start_blocked,
            _ => self.blocked_failure(card).map(|blocked| blocked.reopen),
        };
        refused.is_some_and(Reopen::agent_may_still_run)
    }

    /// Opens a new chat beside an open agent's pane and moves the unsent
    /// message there. The agent keeps its pane, since it may still run.
    fn start_beside_agent(&mut self, card: CardId) -> Task<Message> {
        let Some(mut session) = self
            .chat_return_session(card)
            .and_then(|source| source.fresh_start())
        else {
            return Task::none();
        };
        session.id = TerminalId::new();
        if self.refuse_chat_workspace_write(card) || self.refuse_chat_for_deleting_card(card) {
            return Task::none();
        }
        let (text, attachments) = match self.cards.get_mut(&card) {
            Some(CardRuntime::Chat(runtime)) => {
                let text = runtime.composer.text().trim_end().to_owned();
                let attachments = runtime.take_attachments();
                runtime.replace_draft(text_editor::Content::new());
                (text, attachments)
            }
            _ => (
                self.chat_ui.drafts.remove(&card).unwrap_or_default(),
                self.chat_ui
                    .draft_attachments
                    .remove(&card)
                    .unwrap_or_default(),
            ),
        };
        let prompt = cagents_ui_composer::history::Prompt { text, attachments };
        self.insert_chat_with_draft(session, card, prompt)
    }

    fn show_fresh_draft(&mut self, card: CardId, draft: chat::Session) -> Task<Message> {
        self.chat_forget(card);
        self.forget_saved_draft_echo(card);
        self.cards.insert(card, CardRuntime::Loading);
        self.replace_chat_conversation(card, draft.clone());
        self.start_chat(card, draft, chat::Intent::Start, None, false)
    }

    /// An unpublished pane has no shared edit to fence a resume prepared for
    /// the stopped conversation, so the daemon records its new draft first.
    /// The stopped conversation stays shown, with its composer, until then.
    fn record_local_fresh_draft(
        &mut self,
        card: CardId,
        source: chat::Session,
        requested: chat::Session,
        replacement: chat::Session,
    ) -> Task<Message> {
        let registry = self.workspace_model.identity;
        let endpoint = self.card_endpoint(card);
        let target = self.chat_ui.next_target(card);
        self.chat_ui.phases.insert(
            card,
            Phase::Closing {
                target,
                restart: Some(replacement),
            },
        );
        cosmic::task::future(async move {
            let recorded = source.clone();
            let result = tokio::task::spawn_blocking(move || {
                crate::terminal::connect_ready_daemon_at(
                    fresh_draft_endpoint(endpoint)?,
                    crate::notifications::Application::Cagents,
                )
                .map_err(|error| error.to_string())?
                .client
                .replace_local_chat_draft(registry, card, recorded)
                .map_err(|error| error.reason())
            })
            .await
            .map_err(|error| error.to_string())
            .and_then(|result| result);
            action(Action::LocalFreshRecorded(
                target,
                Box::new(source),
                Box::new(requested),
                result,
            ))
        })
    }

    /// The pane passed every check for a new conversation before the daemon
    /// recorded it, so show the recorded draft unless the pane moved on.
    pub(super) fn install_local_fresh_draft(
        &mut self,
        target: Target,
        source: chat::Session,
        requested: chat::Session,
        result: Result<TerminalId, String>,
    ) -> Task<Message> {
        if self.chat_ui.abandoned.remove(&target).is_some() {
            return Task::none();
        }
        let recording = |phase: &Phase| {
            matches!(
                phase,
                Phase::Closing {
                    restart: Some(_),
                    ..
                }
            )
        };
        let current = self.card_state(target.card).is_some_and(|state| {
            state.existence.is_open()
                && matches!(&state.kind, CardKind::Chat(current) if current == &requested)
        }) && self.chat_return_session(target.card).as_ref() == Some(&source);
        // A reopening workspace holds the draft, as it holds a fresh close.
        if current
            && self
                .chat_ui
                .phases
                .get(&target.card)
                .is_some_and(|phase| phase.target() == target && recording(phase))
            && self.workspace_holds_chat_start(target.card)
            && self.defer_chat_transition_until_writable(
                target,
                Action::LocalFreshRecorded(
                    target,
                    Box::new(source.clone()),
                    Box::new(requested.clone()),
                    result.clone(),
                ),
            )
        {
            return Task::none();
        }
        let Some(Phase::Closing {
            restart: Some(mut draft),
            ..
        }) = self.chat_ui.finish(target, recording)
        else {
            return Task::none();
        };
        if !current {
            return Task::none();
        }
        match result {
            Ok(id) => {
                draft.id = id;
                self.show_fresh_draft(target.card, draft)
            }
            Err(error) => {
                self.say_in_chat(target.card, error);
                Task::none()
            }
        }
    }

    pub(super) fn finish_fresh_conversation(
        &mut self,
        target: Target,
        source: chat::Session,
        requested: chat::Session,
        result: Result<(), String>,
    ) -> Task<Message> {
        if self.chat_ui.abandoned.remove(&target).is_some() {
            return match result {
                Ok(()) => Task::none(),
                Err(_) => self.end_chat(target.card, None, Some(source), close_fresh_conversation),
            };
        }
        let fresh = |phase: &Phase| {
            matches!(
                phase,
                Phase::Closing {
                    restart: Some(_),
                    ..
                }
            )
        };
        if !self
            .chat_ui
            .phases
            .get(&target.card)
            .is_some_and(|phase| phase.target() == target && fresh(phase))
        {
            return Task::none();
        }
        let current = self.card_state(target.card).is_some_and(|state| {
            state.existence.is_open()
                && matches!(&state.kind, CardKind::Chat(current) if current == &requested)
        }) && self.chat_return_session(target.card).as_ref() == Some(&source);
        if current
            && result.is_ok()
            && self.deleting_card_reason(target.card).is_none()
            && self.workspace_holds_chat_start(target.card)
            && self.defer_chat_transition_until_writable(
                target,
                Action::FreshCloseFinished(
                    target,
                    Box::new(source.clone()),
                    Box::new(requested.clone()),
                    Ok(()),
                ),
            )
        {
            return Task::none();
        }
        let Some(Phase::Closing {
            restart: Some(replacement),
            ..
        }) = self.chat_ui.finish(target, fresh)
        else {
            return Task::none();
        };
        if !current {
            return Task::none();
        }
        if let Err(error) = result {
            return self.refuse_chat_close(target.card, source, error);
        }
        if self.workspace_holds_chat_start(target.card)
            || self.chat_awaiting_admission(target.card)
            || self.holds_reopen(target.card)
            || self.shared_views.quarantined.contains(&target.card)
        {
            self.say_in_chat(target.card, WORKSPACE_HOLDS_START);
            return Task::none();
        }
        // The pane says why as the conversation's error.
        if self.deleting_card_reason(target.card).is_some() {
            if let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&target.card) {
                runtime.set_disconnected(true);
                runtime.error = Some("Restart cancelled: the worktree was being deleted.".into());
            }
            self.observe_agent_activity_for_card(target.card, None);
            return self.give_up_put_off(target);
        }
        // Only checked retirement commits the new pointer. Stashing the
        // composer here preserves unsent text and attachments without sending.
        let shared = self.shared_views.has_observed_chat(target.card)
            || self
                .workspace_model
                .views
                .iter()
                .any(|view| view.panes.iter().any(|pane| pane.id == target.card));
        if !shared {
            return self.record_local_fresh_draft(target.card, source, requested, replacement);
        }

        // Keep the stopped pane and unsent composer until the daemon accepts
        // its replacement. The model edit and the start use different connections.
        if let Some(operation) =
            self.queue_shared_fresh_chat(target.card, &requested, replacement.clone())
        {
            self.chat_ui.fresh_starts.insert(
                target.card,
                PendingFreshStart {
                    registry: self.workspace_model.identity,
                    operation,
                    draft: replacement,
                },
            );
        } else {
            self.say_in_chat(
                target.card,
                "The shared chat couldn't be replaced. Try starting a new one again.",
            );
        }
        Task::none()
    }

    /// Whether `card` still shows a stopped conversation that its shared pane
    /// has since replaced, as Start a new conversation in another window
    /// does. The pane keeps its allocation, so only the conversation its
    /// provider named tells the two apart, or, where the update stopped it
    /// before it had one, that the pane now holds a draft. A start or close
    /// under way here settles first; a live conversation is never taken down
    /// this way.
    pub(in crate::app) fn chat_shows_replaced_conversation(
        &self,
        card: CardId,
        canonical: &chat::Session,
    ) -> bool {
        if self.chat_start_pending(card)
            || self.chat_ui.phases.contains_key(&card)
            || self.holds_reopen(card)
        {
            return false;
        }
        let shown = match self.cards.get(&card) {
            Some(CardRuntime::Chat(runtime)) if runtime.reads_unrecorded_chat() => {
                return runtime.session.id == canonical.id && canonical.is_unstarted();
            }
            Some(CardRuntime::Chat(runtime))
                if runtime.start_blocked.is_some()
                    || runtime.disconnected
                    || runtime.provider_stopped() =>
            {
                &runtime.session
            }
            Some(CardRuntime::Failed(terminal_failure::Failure::ChatStart { source, .. })) => {
                source
            }
            _ => return false,
        };
        shown.id == canonical.id
            && shown.launch.session_id.is_some()
            && shown.launch.session_id != canonical.launch.session_id
            && !chat::is_confirmed_identity_update(shown, canonical)
            && !chat::is_retained_resume_successor(shown, canonical)
    }

    /// Lets go of the stopped conversation `card` showed before another
    /// window replaced it, so the pane attaches to what it holds now. What
    /// the reader was composing opens in the new conversation's composer, as
    /// Start a new conversation in this window would keep it. The notice
    /// carries no key: attaching the new conversation settles the card's
    /// attach notices, and this one explains that attachment.
    pub(in crate::app) fn release_replaced_conversation(&mut self, card: CardId, fresh: bool) {
        let unrecorded = matches!(self.cards.get(&card),
            Some(CardRuntime::Chat(runtime)) if runtime.reads_unrecorded_chat());
        self.chat_ui.blocked_starts.remove(&card);
        self.chat_ui.blocked_details.remove(&card);
        self.chat_ui.fresh_offers.remove(&card);
        self.chat_ui.capacity_offers.remove(&card);
        self.clear_chat_account_recovery(card);
        self.resolve_notice(NoticeKey::ChatAttach(card));
        // No provider will say more of a message on its way back.
        if let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&card) {
            let returning =
                runtime.unanswered_take_backs(&mut self.chat_ui.returned_queue_messages);
            runtime.restore_waiting(returning, &mut self.chat_ui.returned_queue_messages);
        }
        // The text was written to a different conversation, so it is never
        // mistaken for a repeat of the new conversation's first message.
        self.carry_unsent_chat(card, false);
        self.chat_ui.resuming_on_attach.remove(&card);
        // Saved prompts belong to the replaced conversation. The new
        // runtime must receive them as draft text, never as a send queue.
        self.draft_saved_queue(card);
        if let Some(resume) = self.chat_ui.held_for_start.remove(&card) {
            let draft = self.chat_ui.drafts.entry(card).or_default();
            *draft = if draft.is_empty() {
                resume.text
            } else {
                format!("{}\n{draft}", resume.text)
            };
        }
        let kept = self.chat_ui.drafts.contains_key(&card)
            || self.chat_ui.draft_attachments.contains_key(&card);
        let explanation = if fresh && unrecorded {
            UNRECORDED_REPLACED_ELSEWHERE
        } else if fresh {
            REPLACED_ELSEWHERE
        } else {
            REPLACED_CONVERSATION
        };
        self.status = Some(TransientNotice::warning(
            Raised::Background,
            if kept {
                format!("{explanation} {REPLACED_KEEPS_MESSAGE}")
            } else {
                explanation.to_owned()
            },
        ));
    }

    pub(in crate::app) fn is_pending_fresh_chat_edit(
        &self,
        card: CardId,
        operation: uuid::Uuid,
    ) -> bool {
        self.chat_ui.fresh_starts.get(&card).is_some_and(|pending| {
            pending.registry == self.workspace_model.identity && pending.operation == operation
        })
    }

    pub(in crate::app) fn settle_fresh_chat_starts(&mut self) -> Task<Message> {
        if self.chat_ui.fresh_starts.is_empty() || self.workspace_write_admission().is_none() {
            return Task::none();
        }
        let mut tasks = Vec::new();
        for (card, pending) in std::mem::take(&mut self.chat_ui.fresh_starts) {
            if pending.registry != self.workspace_model.identity {
                continue;
            }
            let still_open = self
                .card_state(card)
                .is_some_and(|state| state.existence.is_open()
                    && matches!(&state.kind, CardKind::Chat(current) if current.id == pending.draft.id));
            if !still_open {
                continue;
            }
            if self
                .shared_views
                .pending
                .iter()
                .any(|(operation, _, _)| *operation == pending.operation)
            {
                self.chat_ui.fresh_starts.insert(card, pending);
                continue;
            }
            let draft_kind = CardKind::Chat(pending.draft.clone());
            let published = self
                .workspace_model
                .views
                .iter()
                .flat_map(|view| &view.panes)
                .find(|pane| {
                    pane.id == card
                        && crate::workspace_model::views::same_source_kind(&draft_kind, &pane.kind)
                })
                .and_then(|pane| match &pane.kind {
                    CardKind::Chat(session) => Some(session.clone()),
                    _ => None,
                });
            if let Some(saved) = published {
                self.chat_forget(card);
                self.forget_saved_draft_echo(card);
                self.cards.insert(card, CardRuntime::Loading);
                self.replace_chat_conversation(card, saved.clone());
                tasks.push(self.start_chat(card, saved, chat::Intent::Start, None, false));
            }
        }
        Task::batch(tasks)
    }
}

/// The processes of `found` proved to be the conversation's.
fn proved(found: &[crate::terminal::ipc::LostProcess]) -> Vec<crate::terminal::ipc::ProcessStart> {
    found
        .iter()
        .filter(|process| process.proved)
        .map(|process| process.process)
        .collect()
}

#[cfg(test)]
mod device_tests {
    use super::*;

    /// A new draft is recorded only for a pane on the primary, whose
    /// registry is the window's. A pane on a device that isn't connected
    /// is refused with the reason that applies to any other device.
    #[test]
    fn only_the_primarys_panes_record_a_fresh_draft() {
        let primary = crate::device::registry().primary();
        assert!(fresh_draft_endpoint(Ok(primary)) == Ok(primary));
        let away = crate::device::DeviceUnavailable(crate::app::device_keys::away());
        assert_eq!(
            fresh_draft_endpoint(Err(away)).err().as_deref(),
            Some(LOCAL_DRAFT_ELSEWHERE)
        );
    }
}
