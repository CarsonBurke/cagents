//! The update confirmation describes one candidate and one observed inventory.
//! A count alone cannot authorize losing a different conversation or process.

use crate::digest::sha256_hex;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

use crate::{model::TerminalId, terminal_ipc::ShutdownCapability};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Policy {
    WhenIdle,
    Interrupt,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionKind {
    Terminal,
    NativeChat,
}

/// A source's blockers for what keeps it from preparing any update, whatever
/// the update carries. Waiting never clears them; only a service stop installs.
pub const UNRESOLVED_CHECKPOINT: &str = "An earlier update's checkpoint is unresolved.";
pub const PRESERVATION_UNAVAILABLE: &str = "Terminal preservation is unavailable.";
pub const PROVIDER_UNCONFIRMED: &str = "A chat's agent could not be confirmed stopped.";
/// A source's blockers while a chat or terminal closes or opens. They clear by
/// themselves, and the source names no session with them.
pub const SESSION_CLOSING: &str = "Wait for native provider cleanup to finish.";
pub const SESSION_OPENING: &str = "Wait for starting sessions to finish opening.";
const CLEARED_ONLY_BY_SERVICE_STOP: &[&str] = &[
    UNRESOLVED_CHECKPOINT,
    PRESERVATION_UNAVAILABLE,
    PROVIDER_UNCONFIRMED,
];

/// A conversation has a delivery in flight: a run its dispatcher claimed but
/// the provider hasn't started, which is never redispatched after a restart,
/// so it waits under either policy. Daemons before the line that carries
/// unsent runs also send it for runs still queued. The words stay as they are
/// because those daemons send them; the review shows its own.
pub const QUEUED_MESSAGES: &str = "Messages sent to this conversation are still waiting to be delivered. The update waits until it has received them, since queued messages can't be carried through an update.";
/// A source refuses to carry a conversation whose provider stopped without
/// confirming its work settled, and asks for it to be closed. Every source
/// line since the candidate line (128) reports it in exactly these words, so
/// the updater can recognize the one blocker that closing resolves.
pub const STOPPED_WITH_UNSETTLED_WORK: &str = "Its provider stopped but may still hold unfinished work. Close this conversation to release it.";
/// A conversation whose provider already stopped and left nothing to carry.
/// The source does not checkpoint it: its window restarts the saved
/// conversation, as after any daemon restart. The updater recognizes these
/// exact words so it does not require the checkpoint to name it. Every source
/// line reports it in exactly these words, and a settled recovery record
/// re-derives its required owners from them with the current build, so they
/// must never change.
pub const PROVIDER_ENDED: &str =
    "Its provider already stopped. The saved conversation will reopen with a new provider process.";

/// A conversation mid-turn whose review can offer both updates: once it is
/// idle, and at once. It names the update that waits, so it stays true beside
/// a button that interrupts the turn instead.
pub(super) const FINISHING_TURN: &str = "Finishing its turn; updating when idle waits for it.";

const BACKGROUND_WORK: &str = "Its turn finished, but background agents are still running. Review stopping them to continue the update.";
const BACKGROUND_UNSTOPPABLE: &str = "Its provider cannot stop its background agents for an update, so the update waits for them to finish.";
const RETURNING_TO_TERMINAL: &str =
    "Finish the pending return to terminal or close this conversation.";
const PROVIDER_STARTING: &str = "Its provider is not ready yet. This clears on its own once it finishes starting; close the conversation if it does not.";
const UNRECORDED_CONVERSATION: &str = "Its provider has not reported which conversation it is running, so it cannot be resumed after the update. Send it a message or close it.";
const TERMINAL_CANNOT_CARRY: &str = "This terminal cannot preserve its live process through this update; finish it or close it before updating.";
const PAIRED_TERMINAL_CANNOT_CARRY: &str =
    "The paired console cannot preserve its live process through this update.";
/// A conversation whose provider's background commands a preserving update
/// cannot keep running, which its preparation refuses. Only daemons with
/// this cause report it; the review shows its own words.
const DETACHED_WORK_CANNOT_CARRY: &str = "This update can't keep running any commands this conversation's provider started in the background.";
/// A terminal the update carries still holds input its program has not
/// taken, which its preparation would refuse to checkpoint, so the update
/// waits for it. Only daemons with this cause report it; the review shows its
/// own words.
const TERMINAL_INPUT_SETTLING: &str =
    "Input sent to this terminal has not reached its program yet, so the update waits for it.";
const IDLE_CANNOT_CARRY_PREFIX: &str = "Idle conversation cannot be carried: ";

// These two values are encoded in the existing string slot. Reviews use
// their own wording so they can describe either update choice.
const QUEUED_PROMPTS_READY: &str =
    "Its saved conversation will reopen with its unsent prompts queued.";
const AGENT_RUN_UNCONFIRMED: &str = "Updating now ends this agent's run with an unknown outcome.";
const AGENT_RUN_UNCONFIRMED_WITH_QUEUE: &str =
    "Updating now ends this agent's run with an unknown outcome and leaves queued prompts unsent.";
const AGENT_RUN_SUSPENDED_WITH_QUEUE: &str = "Updating now ends this agent's run with an unknown outcome; its queued prompts are kept for after the update.";
const AGENT_RUN_CONTINUES: &str =
    "Updating now stops this agent's turn; it carries on after the update where it can.";
const AGENT_RUN_CONTINUES_WITH_QUEUE: &str = "Updating now stops this agent's turn; it carries on after the update where it can, ahead of its queued prompts.";

/// The reason for an update disposition. The existing wire and on-disk review
/// records store text, so their fixed messages are decoded at this boundary.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(from = "String")]
pub enum SessionCause {
    PendingDelivery,
    QueuedPromptsReady,
    ProviderEnded,
    UnsettledProvider,
    BackgroundWork,
    /// Interrupting would leave background agents the update cannot stop, so
    /// it waits for them under either policy.
    BackgroundUnstoppable,
    ReturningToTerminal,
    ProviderStarting,
    UnrecordedConversation,
    TerminalCannotCarry,
    PairedTerminalCannotCarry,
    DetachedWorkCannotCarry,
    /// A terminal still delivering input to its program, which the update
    /// waits for under either policy, since it never interrupts a terminal.
    TerminalInputSettling,
    AgentRunUnconfirmed {
        queued_prompts: QueuedPrompts,
    },
    /// An idle, non-live conversation that cannot be checkpointed as-is and can
    /// be parked explicitly to continue updating without stopping live work.
    IdleCannotCarry(String),
    Detail(String),
}

/// What an update that stops an agent's run does to the prompts queued behind
/// it. The source daemon reports this, since it decides how the run stops.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QueuedPrompts {
    None,
    /// A source before [`crate::terminal_ipc::UPDATE_SUSPENSION_PROTOCOL`]
    /// interrupts a run as its owner would, which some providers answer by
    /// withdrawing the prompts queued behind it.
    Withdrawable,
    /// The source suspends the run for the update and keeps its queue, which
    /// whichever daemon serves next sends in order.
    Kept,
    /// The source suspends the run for the update, and whichever daemon
    /// serves next carries on its turn as the same run where it can.
    Continues,
    /// [`Self::Continues`], then sends the prompts queued behind the run, in
    /// order.
    ContinuesWithQueue,
}

impl SessionCause {
    pub fn as_str(&self) -> &str {
        match self {
            Self::PendingDelivery => QUEUED_MESSAGES,
            Self::QueuedPromptsReady => QUEUED_PROMPTS_READY,
            Self::ProviderEnded => PROVIDER_ENDED,
            Self::UnsettledProvider => STOPPED_WITH_UNSETTLED_WORK,
            Self::BackgroundWork => BACKGROUND_WORK,
            Self::BackgroundUnstoppable => BACKGROUND_UNSTOPPABLE,
            Self::ReturningToTerminal => RETURNING_TO_TERMINAL,
            Self::ProviderStarting => PROVIDER_STARTING,
            Self::UnrecordedConversation => UNRECORDED_CONVERSATION,
            Self::TerminalCannotCarry => TERMINAL_CANNOT_CARRY,
            Self::PairedTerminalCannotCarry => PAIRED_TERMINAL_CANNOT_CARRY,
            Self::DetachedWorkCannotCarry => DETACHED_WORK_CANNOT_CARRY,
            Self::TerminalInputSettling => TERMINAL_INPUT_SETTLING,
            Self::AgentRunUnconfirmed { queued_prompts } => match queued_prompts {
                QueuedPrompts::None => AGENT_RUN_UNCONFIRMED,
                QueuedPrompts::Withdrawable => AGENT_RUN_UNCONFIRMED_WITH_QUEUE,
                QueuedPrompts::Kept => AGENT_RUN_SUSPENDED_WITH_QUEUE,
                QueuedPrompts::Continues => AGENT_RUN_CONTINUES,
                QueuedPrompts::ContinuesWithQueue => AGENT_RUN_CONTINUES_WITH_QUEUE,
            },
            Self::IdleCannotCarry(text) | Self::Detail(text) => text,
        }
    }

    pub fn idle_cannot_carry(detail: impl AsRef<str>) -> Self {
        let detail = detail.as_ref().trim();
        let detail = detail
            .strip_prefix(IDLE_CANNOT_CARRY_PREFIX)
            .unwrap_or(detail);
        Self::IdleCannotCarry(format!("{IDLE_CANNOT_CARRY_PREFIX}{detail}"))
    }

    pub fn idle_detail(&self) -> Option<&str> {
        match self {
            Self::IdleCannotCarry(text) => text.strip_prefix(IDLE_CANNOT_CARRY_PREFIX),
            _ => None,
        }
    }

    /// Only conversations explicitly marked by a daemon that proved the chat
    /// is idle (no active turn, no queued delivery, no background subagents,
    /// and no live paired terminal) are parkable. Legacy `UnrecordedConversation`
    /// from older daemons (`v0.2.15`) stays non-parkable so busy/queued chats
    /// on older sources are never misclassified.
    pub fn is_parkable_idle(&self) -> bool {
        matches!(self, Self::IdleCannotCarry(_))
    }

    pub fn unconfirmed_agent_run(&self) -> bool {
        matches!(self, Self::AgentRunUnconfirmed { .. })
    }

    fn permits_agent_run_warning(&self, observed: &Self) -> bool {
        // A warning about a queue covers a gentler one, never a harsher one.
        let severity = |queue: QueuedPrompts| match queue {
            QueuedPrompts::Continues => 0,
            QueuedPrompts::ContinuesWithQueue => 1,
            QueuedPrompts::None => 2,
            QueuedPrompts::Kept => 3,
            QueuedPrompts::Withdrawable => 4,
        };
        match (self, observed) {
            (
                Self::AgentRunUnconfirmed { queued_prompts },
                Self::AgentRunUnconfirmed {
                    queued_prompts: observed,
                },
            ) => severity(*queued_prompts) >= severity(*observed),
            (_, Self::AgentRunUnconfirmed { .. }) => false,
            _ => true,
        }
    }
}

impl From<String> for SessionCause {
    fn from(text: String) -> Self {
        match text.as_str() {
            QUEUED_MESSAGES => Self::PendingDelivery,
            QUEUED_PROMPTS_READY => Self::QueuedPromptsReady,
            PROVIDER_ENDED => Self::ProviderEnded,
            STOPPED_WITH_UNSETTLED_WORK => Self::UnsettledProvider,
            BACKGROUND_WORK => Self::BackgroundWork,
            BACKGROUND_UNSTOPPABLE => Self::BackgroundUnstoppable,
            RETURNING_TO_TERMINAL => Self::ReturningToTerminal,
            PROVIDER_STARTING => Self::ProviderStarting,
            UNRECORDED_CONVERSATION => Self::UnrecordedConversation,
            TERMINAL_CANNOT_CARRY => Self::TerminalCannotCarry,
            PAIRED_TERMINAL_CANNOT_CARRY => Self::PairedTerminalCannotCarry,
            DETACHED_WORK_CANNOT_CARRY => Self::DetachedWorkCannotCarry,
            TERMINAL_INPUT_SETTLING => Self::TerminalInputSettling,
            AGENT_RUN_UNCONFIRMED => Self::AgentRunUnconfirmed {
                queued_prompts: QueuedPrompts::None,
            },
            AGENT_RUN_UNCONFIRMED_WITH_QUEUE => Self::AgentRunUnconfirmed {
                queued_prompts: QueuedPrompts::Withdrawable,
            },
            AGENT_RUN_SUSPENDED_WITH_QUEUE => Self::AgentRunUnconfirmed {
                queued_prompts: QueuedPrompts::Kept,
            },
            AGENT_RUN_CONTINUES => Self::AgentRunUnconfirmed {
                queued_prompts: QueuedPrompts::Continues,
            },
            AGENT_RUN_CONTINUES_WITH_QUEUE => Self::AgentRunUnconfirmed {
                queued_prompts: QueuedPrompts::ContinuesWithQueue,
            },
            _ if text.starts_with(IDLE_CANNOT_CARRY_PREFIX) => Self::IdleCannotCarry(text),
            _ => Self::Detail(text),
        }
    }
}

impl From<&str> for SessionCause {
    fn from(text: &str) -> Self {
        text.to_owned().into()
    }
}

impl Serialize for SessionCause {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl std::fmt::Display for SessionCause {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Disposition {
    Continues,
    Resumes,
    WaitsForIdle,
    Interrupted,
    ResumePicker,
    Blocked,
}

/// The activity that must settle before an update can continue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaitReason {
    FinishingTurn,
    PendingDelivery,
    /// A terminal still delivering input to its program. Interrupting
    /// never applies to it.
    TerminalInput,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionImpact {
    pub id: TerminalId,
    pub kind: SessionKind,
    pub title: String,
    /// Hash of the exact source descriptor and its process ownership evidence.
    /// Recipes and credentials never belong in an impact preview.
    pub identity: String,
    pub disposition: Disposition,
    pub reason: SessionCause,
    /// Input can hold the update while the conversation has its own work.
    #[serde(skip)]
    pub paired_input_pending: bool,
    /// Whether this updater's review only approved an input wait for this
    /// owner. Refreshing activity cannot enlarge that approval.
    #[serde(skip)]
    pub input_only_consent: Option<bool>,
    /// Exact background tasks this interruption would stop. An idle wait or
    /// live process carry never authorizes terminating these tasks.
    pub interrupted_subagents: Vec<String>,
}

/// Safe presentation shared by the native dialog, copied details and terminal
/// review. Transport diagnostics remain in the source impact, not this model.
#[derive(Debug, PartialEq, Eq)]
pub struct SessionReview {
    pub id: TerminalId,
    pub kind: SessionKind,
    pub title: String,
    pub disposition: Disposition,
    pub wait_reason: Option<WaitReason>,
    pub reason: String,
    pub warns_about_agent_run: bool,
    /// It waits for background tasks nothing the update sends can stop.
    pub waits_for_tasks: bool,
    /// Its provider stopped before the update, which starts and stops nothing.
    pub already_stopped: bool,
}

impl SessionReview {
    pub fn label(&self) -> &'static str {
        if self.wait_reason == Some(WaitReason::TerminalInput) {
            "Waits for input"
        } else if self.waits_for_tasks {
            "Waits for tasks"
        } else if self.already_stopped {
            "Already stopped"
        } else {
            self.disposition.label()
        }
    }
}

impl SessionImpact {
    pub fn wait_reason(&self) -> Option<WaitReason> {
        match self.disposition {
            Disposition::WaitsForIdle if self.reason == SessionCause::PendingDelivery => {
                Some(WaitReason::PendingDelivery)
            }
            Disposition::WaitsForIdle if self.reason == SessionCause::TerminalInputSettling => {
                Some(WaitReason::TerminalInput)
            }
            Disposition::WaitsForIdle => Some(WaitReason::FinishingTurn),
            Disposition::Resumes | Disposition::Continues if self.settles_terminal_input() => {
                Some(WaitReason::TerminalInput)
            }
            _ => None,
        }
    }

    /// A standalone terminal or a conversation's paired terminal still
    /// delivering input to its program.
    pub fn settles_terminal_input(&self) -> bool {
        self.disposition != Disposition::Blocked
            && (self.paired_input_pending
                || (self.disposition == Disposition::WaitsForIdle
                    && self.reason == SessionCause::TerminalInputSettling))
    }

    pub fn waits_for_work(&self) -> bool {
        self.disposition == Disposition::WaitsForIdle || self.settles_terminal_input()
    }

    /// Whether it waits for background tasks nothing the update sends can
    /// stop, rather than for a turn an interruption would end.
    pub fn waits_for_tasks(&self) -> bool {
        self.wait_reason() == Some(WaitReason::FinishingTurn)
            && self.reason == SessionCause::BackgroundUnstoppable
    }

    fn input_only_consent(&self) -> bool {
        self.input_only_consent
            .unwrap_or_else(|| self.shows_only_input_wait())
    }

    fn shows_only_input_wait(&self) -> bool {
        self.kind == SessionKind::NativeChat
            && self.wait_reason() == Some(WaitReason::TerminalInput)
    }

    fn permits_agent_run_warning(&self, observed: &Self, policy: Policy) -> bool {
        match (policy, self.disposition, observed.disposition) {
            // This risk is disclosed as a consequence of updating sooner.
            (Policy::WhenIdle, _, Disposition::WaitsForIdle) => true,
            // A wait never accepted this risk for the handoff itself.
            (Policy::WhenIdle, Disposition::WaitsForIdle, _) => {
                !observed.reason.unconfirmed_agent_run()
            }
            _ => self.reason.permits_agent_run_warning(&observed.reason),
        }
    }

    /// Whether this blocked session is an idle conversation with no live work
    /// that can be parked explicitly to continue updating.
    pub fn is_parkable_idle(&self) -> bool {
        self.kind == SessionKind::NativeChat
            && self.disposition == Disposition::Blocked
            && self.interrupted_subagents.is_empty()
            && self.reason.is_parkable_idle()
    }

    /// Whether the source's checkpoint must carry this owner. Only a
    /// conversation whose provider already ended is reviewed without one.
    pub fn checkpointed(&self) -> bool {
        !self.already_stopped()
    }

    /// Whether this chat's provider stopped before the update. Its row says
    /// [`Disposition::Resumes`], as it always has, but whether it starts again
    /// by itself afterwards depends on its provider, so no review promises it.
    pub fn already_stopped(&self) -> bool {
        self.kind == SessionKind::NativeChat
            && self.disposition == Disposition::Resumes
            && self.reason == SessionCause::ProviderEnded
    }

    pub fn review(&self) -> SessionReview {
        self.review_naming(None)
    }

    /// [`Self::review`], naming the background tasks an interruption stops
    /// where `named` knows them by the IDs this impact lists.
    pub fn review_naming(
        &self,
        named: Option<&BTreeMap<String, crate::chat::HeldSubagent>>,
    ) -> SessionReview {
        let wait_reason = self.wait_reason();
        let input_wait = || {
            let terminal = match self.kind {
                SessionKind::Terminal => "this terminal",
                SessionKind::NativeChat => "this chat's terminal",
            };
            format!(
                "Input sent to {terminal} hasn't reached its program yet. The update waits so none of it is lost. Cancel the update if the program isn't reading input."
            )
        };
        let tasks = self.interrupted_subagents.len();
        let listed = named
            .and_then(|named| {
                self.interrupted_subagents
                    .iter()
                    .filter_map(|id| named.get(id))
                    .collect::<crate::chat::Held>()
                    .names()
            })
            .map_or_else(String::new, |names| format!(" ({names})"));
        let warns_about_agent_run = self.kind == SessionKind::NativeChat
            && matches!(
                self.disposition,
                Disposition::Continues
                    | Disposition::Resumes
                    | Disposition::WaitsForIdle
                    | Disposition::Interrupted
            )
            && self.reason.unconfirmed_agent_run();
        let mut reason: String = match self.disposition {
            Disposition::Continues => match self.kind {
                SessionKind::Terminal => "The terminal and its running processes stay alive.".into(),
                SessionKind::NativeChat if warns_about_agent_run => "The chat keeps running.".into(),
                SessionKind::NativeChat => "The chat and its running work stay alive.".into(),
            },
            Disposition::Resumes if self.already_stopped() => {
                "Its provider already stopped. The saved chat is kept.".into()
            }
            Disposition::Resumes => "Restarts on its recorded chat.".into(),
            Disposition::WaitsForIdle => {
                if wait_reason == Some(WaitReason::PendingDelivery) {
                    "Messages sent to it are still being delivered; the update waits for them.".into()
                } else if wait_reason == Some(WaitReason::TerminalInput) {
                    input_wait()
                } else if self.reason == SessionCause::BackgroundUnstoppable {
                    // Nothing lists these, since the update stops none of
                    // them; the review names every live one it knows.
                    let held: crate::chat::Held = named.into_iter().flat_map(|named| named.values()).collect();
                    let names = held.names();
                    let one = names.is_some() && held.len() == 1;
                    let subject = names.map_or_else(
                        || "Its background tasks".into(),
                        |names| format!("{} ({names})", capitalized(&its_background_tasks(held.len()))),
                    );
                    let (keeps, them) = if one { ("keeps", "it") } else { ("keep", "them") };
                    format!("{subject} {keeps} running; the update waits for {them} to finish, then interrupts its turn if it is still running.")
                } else if tasks == 0 {
                    FINISHING_TURN.into()
                } else {
                    format!("Finishing its turn; interrupting now also stops {}{listed}; background work will not resume automatically.", its_background_tasks(tasks))
                }
            },
            Disposition::Interrupted => {
                if tasks == 0 {
                    "Its current turn is interrupted.".into()
                } else {
                    format!("Its current turn and {}{listed} stop; background work will not resume automatically.", its_background_tasks(tasks))
                }
            }
            Disposition::ResumePicker => "Its chat cannot reopen automatically.".into(),
            Disposition::Blocked => match &self.reason {
                SessionCause::BackgroundWork => BACKGROUND_WORK.into(),
                SessionCause::UnsettledProvider => "Its provider stopped with unfinished work. Close this chat before updating.".into(),
                SessionCause::ReturningToTerminal => "This chat is opening in a terminal. Wait for it to finish, or close the chat, before updating.".into(),
                SessionCause::ProviderStarting => "Its provider is still starting. Wait for it to finish, then try the update again.".into(),
                SessionCause::UnrecordedConversation => "This chat has not been recorded yet. Send it a message or close it before updating.".into(),
                SessionCause::TerminalCannotCarry => "Its running processes cannot be preserved through this update. Finish their work or close this terminal before updating.".into(),
                SessionCause::PairedTerminalCannotCarry => "Its terminal cannot keep running through this update. Finish its work or close it before updating.".into(),
                SessionCause::DetachedWorkCannotCarry => "This update can't keep running any commands its provider started in the background, so updating would stop this chat and those commands.".into(),
                SessionCause::IdleCannotCarry(_) => {
                    let detail = self.reason.idle_detail().unwrap_or_default();
                    match known_detail_reason(detail) {
                        Some(summary) => format!(
                            "{summary} You can close or park this idle chat to continue updating."
                        ),
                        None => "This idle chat could not be prepared for this update. You can close or park it to continue updating.".into(),
                    }
                }
                SessionCause::Detail(detail) => known_detail_reason(detail)
                    .unwrap_or_else(|| generic_blocked_reason(self.kind))
                    .into(),
                _ => generic_blocked_reason(self.kind).into(),
            },
        };
        if warns_about_agent_run
            && let SessionCause::AgentRunUnconfirmed { queued_prompts } = self.reason
        {
            reason.push_str(if self.disposition == Disposition::WaitsForIdle {
                " Updating now"
            } else {
                " Updating"
            });
            // An older source interrupts the run as its owner would, which
            // withdraws the prompts queued behind it where the provider's
            // interrupt also stops background agents; a newer one suspends
            // the run and keeps them, and a current one carries the run on
            // after the update (#5571). Messages other agents sent arrive
            // after the update either way.
            reason.push_str(match queued_prompts {
                QueuedPrompts::None => " ends this agent’s current run as stopped; the agent takes new prompts after the update.",
                QueuedPrompts::Withdrawable => " ends this agent’s current run as stopped and can withdraw the prompts queued behind it, unsent; messages from other agents are still sent after the update.",
                QueuedPrompts::Kept => " ends this agent’s current run as stopped; the prompts queued behind it are kept and sent after the update, in order.",
                QueuedPrompts::Continues => " stops this agent’s current turn; after the update it carries on from where it stopped, where its chat can.",
                QueuedPrompts::ContinuesWithQueue => " stops this agent’s current turn; after the update it carries on from where it stopped, where its chat can, then takes the prompts queued behind it, in order.",
            });
        }
        if self.paired_input_pending && self.disposition != Disposition::Blocked {
            reason.push(' ');
            reason.push_str(&input_wait());
        }
        SessionReview {
            id: self.id,
            kind: self.kind,
            title: self.title.clone(),
            disposition: self.disposition,
            wait_reason,
            reason,
            warns_about_agent_run,
            waits_for_tasks: self.waits_for_tasks(),
            already_stopped: self.already_stopped(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(remote = "Self")]
pub struct DaemonImpact {
    pub capability: ShutdownCapability,
    pub policy: Policy,
    pub sessions: Vec<SessionImpact>,
    pub blockers: Vec<String>,
}

const PAIRED_TERMINAL_IDENTITY_PREFIX: &str = "paired-terminal:";

impl Serialize for DaemonImpact {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        // Older updaters understand a terminal input wait as its own row.
        // Keep the native chat row intact so its work and warnings stay visible.
        if !self
            .sessions
            .iter()
            .any(|session| session.paired_input_pending)
        {
            return Self::serialize(self, serializer);
        }
        let mut wire = self.clone();
        wire.sessions.extend(
            self.sessions
                .iter()
                .filter(|session| session.paired_input_pending)
                .map(|chat| SessionImpact {
                    id: chat.id,
                    kind: SessionKind::Terminal,
                    title: chat.title.clone(),
                    identity: format!("{PAIRED_TERMINAL_IDENTITY_PREFIX}{}", chat.identity),
                    disposition: Disposition::WaitsForIdle,
                    reason: SessionCause::TerminalInputSettling,
                    paired_input_pending: false,
                    input_only_consent: None,
                    interrupted_subagents: Vec::new(),
                }),
        );
        Self::serialize(&wire, serializer)
    }
}

impl<'de> Deserialize<'de> for DaemonImpact {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut impact = Self::deserialize(deserializer)?;
        if !impact.sessions.iter().any(|session| {
            session.kind == SessionKind::Terminal
                && session
                    .identity
                    .starts_with(PAIRED_TERMINAL_IDENTITY_PREFIX)
        }) {
            return Ok(impact);
        }
        let native: BTreeMap<_, _> = impact
            .sessions
            .iter()
            .filter(|session| session.kind == SessionKind::NativeChat)
            .map(|session| (session.id, session.identity.clone()))
            .collect();
        let mut paired = BTreeSet::new();
        impact.sessions.retain(|session| {
            if session.kind == SessionKind::Terminal
                && session.settles_terminal_input()
                && session
                    .identity
                    .strip_prefix(PAIRED_TERMINAL_IDENTITY_PREFIX)
                    .is_some_and(|owner| {
                        native
                            .get(&session.id)
                            .is_some_and(|identity| identity == owner)
                    })
            {
                paired.insert(session.id);
                return false;
            }
            true
        });
        for session in &mut impact.sessions {
            session.paired_input_pending =
                session.kind == SessionKind::NativeChat && paired.contains(&session.id);
        }
        Ok(impact)
    }
}

/// When a consent check is made: while the person can still answer the
/// review, or after they confirmed it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Stage {
    Review,
    Confirmed,
}

impl Disposition {
    /// The name of this outcome beside a session in an update preview.
    pub fn label(self) -> &'static str {
        match self {
            Self::Continues => "Continues",
            Self::Resumes => "Resumes",
            Self::WaitsForIdle => "Waits for idle",
            Self::Interrupted => "Interrupted",
            Self::ResumePicker => "Choose a chat",
            Self::Blocked => "Needs attention",
        }
    }
}

impl DaemonImpact {
    fn keep_input_consent(&self, observed: &mut Self, granted: bool) {
        let approved: BTreeMap<_, _> = self
            .sessions
            .iter()
            .map(|session| ((session.id, session.kind), session))
            .collect();
        for current in &mut observed.sessions {
            if let Some(previous) = approved.get(&(current.id, current.kind))
                && previous.identity == current.identity
            {
                let displayed = current.shows_only_input_wait();
                let restricted = previous.input_only_consent() || (!granted && displayed);
                current.input_only_consent = (restricted != displayed).then_some(restricted);
            }
        }
    }

    /// Whether `observed` is blocked anew, and only while a chat or terminal
    /// closes or opens.
    pub fn only_passing_blockers_added(&self, observed: &Self) -> bool {
        let mut added = observed
            .blockers
            .iter()
            .filter(|blocker| !self.blockers.contains(blocker))
            .peekable();
        added.peek().is_some()
            && added.all(|blocker| matches!(blocker.as_str(), SESSION_CLOSING | SESSION_OPENING))
    }

    /// Compatibility protocols carry free-form diagnostics. Only known fixed
    /// messages have specific recovery instructions; never echo unknown text.
    pub fn review_notices(&self) -> Vec<String> {
        let mut notices = Vec::new();
        for blocker in &self.blockers {
            let notice = match blocker.as_str() {
                SESSION_CLOSING => {
                    "A chat is still closing. Wait for it to finish before updating."
                }
                SESSION_OPENING => {
                    "Chats and terminals are still starting. Wait for them to finish opening before updating."
                }
                "Finish saving the pending return to terminal." => {
                    "A chat opened in a terminal is not saved yet. Wait for it to save before updating."
                }
                "Additional agent launches must settle before updating" => {
                    "Agents are still starting. Wait for them to finish opening before updating."
                }
                "Additional automation prechecks must settle before updating" => {
                    "Scheduled work is still being checked. Wait for it to finish before updating."
                }
                UNRESOLVED_CHECKPOINT => {
                    "An earlier update did not finish, and waiting will not clear it. Installing this update means stopping the background service and the work running in it."
                }
                PRESERVATION_UNAVAILABLE => {
                    "Running work cannot be kept through this update, and waiting will not change that. Installing it means stopping the background service and the work running in it."
                }
                PROVIDER_UNCONFIRMED => {
                    "An agent could not be confirmed stopped, and waiting will not change that. Installing this update means stopping the background service and the work running in it."
                }
                _ => {
                    "The update could not confirm that running work can be preserved. Let pending work finish, check that chats and terminals respond, then try the update again."
                }
            };
            if !notices.iter().any(|existing| existing == notice) {
                notices.push(notice.to_owned());
            }
        }
        notices
    }

    /// What waiting for background tasks means for the whole update: no
    /// other chat is interrupted while it lasts, and it doesn't last forever.
    pub fn task_wait_notice(&self) -> Option<String> {
        if self.blocked() || !self.sessions.iter().any(SessionImpact::waits_for_tasks) {
            return None;
        }
        let hours = super::confirmation::DRAIN_LIMIT.as_secs() / 3600;
        let interrupts = self
            .sessions
            .iter()
            .any(|session| session.disposition == Disposition::Interrupted);
        Some(if interrupts {
            format!(
                "Nothing is interrupted until the background tasks this update is waiting for have finished. If they're still running after {hours} hours, the update gives up without interrupting anything."
            )
        } else {
            format!(
                "The update can't start until the background tasks it's waiting for have finished. If they're still running after {hours} hours, it gives up."
            )
        })
    }

    /// Whether something holds the update back that waiting never clears,
    /// so it installs only by stopping the background service.
    pub fn needs_service_stop_to_install(&self) -> bool {
        self.blockers
            .iter()
            .any(|blocker| CLEARED_ONLY_BY_SERVICE_STOP.contains(&blocker.as_str()))
    }

    /// Whether something has to be resolved by hand before the update can
    /// install. A conversation the update waits on is not that.
    pub fn blocked(&self) -> bool {
        !self.blockers.is_empty()
            || self
                .sessions
                .iter()
                .any(|session| session.disposition == Disposition::Blocked)
    }

    /// Idle, non-live conversations that block checkpointing as-is and can be
    /// parked explicitly without stopping live terminals or active turns.
    pub fn parkable_idle_sessions(&self) -> Vec<&SessionImpact> {
        self.sessions
            .iter()
            .filter(|session| session.is_parkable_idle())
            .collect()
    }

    /// Whether every blocker in this daemon impact is an idle, non-live
    /// conversation that can be parked explicitly from the update review
    /// without interrupting active turns or stopping live terminals.
    pub fn parkable_idle_only(&self) -> bool {
        self.blockers.is_empty()
            && self
                .sessions
                .iter()
                .any(|session| session.disposition == Disposition::Blocked)
            && !self
                .sessions
                .iter()
                .any(|session| session.disposition == Disposition::Interrupted)
            && self.sessions.iter().all(|session| {
                session.disposition != Disposition::Blocked || session.is_parkable_idle()
            })
    }

    /// Exact digest binding explicit "park idle sessions" consent to this
    /// source daemon and the exact set of parkable idle conversations.
    pub fn parkable_idle_digest(&self) -> Option<String> {
        if !self.parkable_idle_only() {
            return None;
        }
        let mut sessions: Vec<_> = self
            .parkable_idle_sessions()
            .into_iter()
            .map(|session| (session.id, session.identity.as_str()))
            .collect();
        sessions.sort_by_key(|(id, _)| *id);
        let bytes = serde_json::to_vec(&(&self.capability.proof, &sessions)).ok()?;
        Some(sha256_hex(bytes))
    }

    /// Action label when the only blockers are idle conversations that can be
    /// parked explicitly to proceed with the update.
    pub fn park_idle_action_label(&self) -> Option<String> {
        if !self.parkable_idle_only() {
            return None;
        }
        match self.parkable_idle_sessions().len() {
            0 => None,
            1 => Some("Update anyway (park 1 idle chat)".into()),
            count => Some(format!("Update anyway (park {count} idle chats)")),
        }
    }

    pub fn ready(&self) -> bool {
        self.blockers.is_empty()
            && self.sessions.iter().all(|session| {
                session.disposition != Disposition::Blocked && !session.waits_for_work()
            })
    }

    /// Whether all that keeps this impact from being [ready](Self::ready) is
    /// terminals still delivering input to their programs, which the update
    /// waits for.
    pub fn settling_terminal_input(&self) -> bool {
        self.blockers.is_empty()
            && self
                .sessions
                .iter()
                .any(SessionImpact::settles_terminal_input)
            && self.sessions.iter().all(|session| {
                session.disposition != Disposition::Blocked
                    && (session.disposition != Disposition::WaitsForIdle
                        || session.wait_reason() == Some(WaitReason::TerminalInput))
            })
    }

    /// An idle approval can outlive a turn that starts, new warnings about
    /// interrupting one, and new background tasks an interruption would stop.
    /// A separate choice to interrupt still has to show them.
    pub(super) fn expands_interruption_warning(&self, observed: &Self) -> bool {
        let works = |session: &SessionImpact| {
            session.kind == SessionKind::NativeChat
                && session.wait_reason() == Some(WaitReason::FinishingTurn)
        };
        observed.sessions.iter().any(|current| {
            let previous = self
                .sessions
                .iter()
                .find(|previous| previous.id == current.id && previous.kind == current.kind);
            current.disposition == Disposition::WaitsForIdle
                && (works(current) && !previous.is_some_and(works)
                    || current.reason.unconfirmed_agent_run()
                        && !previous.is_some_and(|previous| {
                            previous.reason.permits_agent_run_warning(&current.reason)
                        })
                    || current.interrupted_subagents.iter().any(|task| {
                        !previous
                            .is_some_and(|previous| previous.interrupted_subagents.contains(task))
                    }))
        })
    }

    /// A renewed short-lived capability may retain consent only for the same
    /// daemon and exact session owners. Waiting authorizes the observed busy
    /// conversations to become idle; it never authorizes an extra interruption.
    /// Interrupting authorizes stopping the turns of the reviewed
    /// conversations, whenever they run, and the background tasks the review
    /// lists; a review that lists more must be answered again.
    pub fn preserves_consent(&self, observed: &Self) -> bool {
        self.consents(observed, Stage::Review)
    }

    /// What the source reports, with each conversation the person confirmed
    /// the update waits for, because nothing it sends stops its background
    /// tasks, still a wait while they run. A turn its provider starts
    /// meanwhile could take them along, so the source reports them
    /// interrupted; but the person was told they keep running, so the
    /// update goes on waiting until they end.
    pub fn keeping_waits(&self, mut observed: Self) -> Self {
        for current in &mut observed.sessions {
            if let Some(previous) = self
                .sessions
                .iter()
                .find(|previous| previous.id == current.id && previous.kind == current.kind)
                && previous.disposition == Disposition::WaitsForIdle
                && previous.reason == SessionCause::BackgroundUnstoppable
                && previous.identity == current.identity
                && current.disposition == Disposition::Interrupted
                && !current.interrupted_subagents.is_empty()
            {
                *current = previous.clone();
            }
        }
        observed
    }

    /// This confirmed wait, covering as well what only makes it longer in
    /// `observed`: a reviewed conversation that was idle and works again,
    /// because its turn started before the update held new ones or its
    /// provider or a message on its way started it since, and background
    /// tasks a turn it waits for started. The person chose to let turns
    /// finish, and waiting stops nothing. Only the wait itself may widen so:
    /// a step past it takes a working conversation as a change, and choosing
    /// to interrupt instead needs a review that lists the new tasks.
    ///
    /// Under either policy a chat or terminal that has closed since is left
    /// out: nothing is done to it any more. One that replaced it has its own
    /// ID or identity, and still needs an answer. So does one this update
    /// would have ended: its review only asked to see the list of what stops,
    /// and nobody has said yet that the rest may go ahead.
    pub fn waiting_again(&self, observed: &Self) -> Self {
        let mut waits = self.clone();
        waits.sessions.retain(|session| {
            session.disposition == Disposition::Blocked
                || observed
                    .sessions
                    .iter()
                    .any(|current| current.id == session.id && current.kind == session.kind)
        });
        if self.policy != Policy::WhenIdle {
            return waits;
        }
        for session in &mut waits.sessions {
            if session.kind == SessionKind::NativeChat
                && matches!(
                    session.disposition,
                    Disposition::WaitsForIdle | Disposition::Resumes | Disposition::Continues
                )
                && let Some(current) = observed.sessions.iter().find(|current| {
                    current.id == session.id
                        && current.kind == session.kind
                        && current.disposition == Disposition::WaitsForIdle
                })
            {
                session.disposition = Disposition::WaitsForIdle;
                // Whether a message is still on its way or its turn runs.
                session.reason.clone_from(&current.reason);
                session
                    .interrupted_subagents
                    .clone_from(&current.interrupted_subagents);
            }
        }
        waits
    }

    /// Whether this confirmed impact still covers what the source reports
    /// now, as every step after confirmation checks before going on. It is
    /// [`Self::preserves_consent`], except that an interrupted conversation's
    /// background tasks stop with it, including any its turn started since
    /// the review: once the update holds new turns, only that turn can have
    /// started them, and the person chose to stop it. Refusing instead would
    /// fail an update after it was confirmed.
    pub fn covers(&self, observed: &Self) -> bool {
        self.consents(observed, Stage::Confirmed)
    }

    fn consents(&self, observed: &Self, stage: Stage) -> bool {
        self.consent_gap(observed, stage).is_none()
    }

    /// What [`Self::covers`] finds no longer covered, named so a refusal
    /// says which conversation and which part of its review changed.
    pub fn uncovered(&self, observed: &Self) -> Option<String> {
        self.consent_gap(observed, Stage::Confirmed)
    }

    /// The first difference between this consent and `observed` that the
    /// consent at `stage` does not cover, or `None` when it covers them all.
    fn consent_gap(&self, observed: &Self, stage: Stage) -> Option<String> {
        fn keyed(
            sessions: &[SessionImpact],
        ) -> BTreeMap<(TerminalId, SessionKind), &SessionImpact> {
            sessions
                .iter()
                .map(|session| ((session.id, session.kind), session))
                .collect()
        }
        if self.policy != observed.policy {
            return Some("the source answered for a different way of updating".into());
        }
        if self.capability.proof != observed.capability.proof {
            return Some("the background service is a different one".into());
        }
        if self.blockers != observed.blockers {
            let list = |blockers: &[String]| match blockers {
                [] => "nothing".to_owned(),
                blockers => blockers.join("; "),
            };
            return Some(format!(
                "what blocks the update changed from {} to {}",
                list(&self.blockers),
                list(&observed.blockers)
            ));
        }
        let previous = keyed(&self.sessions);
        let current = keyed(&observed.sessions);
        if self.sessions.len() != observed.sessions.len()
            || previous.len() != self.sessions.len()
            || current.len() != observed.sessions.len()
            || previous.keys().any(|key| !current.contains_key(key))
        {
            let added: Vec<&str> = observed
                .sessions
                .iter()
                .filter(|session| !previous.contains_key(&(session.id, session.kind)))
                .map(|session| session.title.as_str())
                .take(3)
                .collect();
            let removed: Vec<&str> = self
                .sessions
                .iter()
                .filter(|session| !current.contains_key(&(session.id, session.kind)))
                .map(|session| session.title.as_str())
                .take(3)
                .collect();
            let mut detail = Vec::new();
            if !added.is_empty() {
                detail.push(format!("added: {}", added.join(", ")));
            }
            if !removed.is_empty() {
                detail.push(format!("removed: {}", removed.join(", ")));
            }
            return Some(if detail.is_empty() {
                "its chats and terminals are no longer those reviewed".into()
            } else {
                format!(
                    "its chats and terminals are no longer those reviewed ({})",
                    detail.join("; ")
                )
            });
        }
        previous
            .iter()
            .find_map(|(key, previous)| self.session_consent_gap(previous, current[key], stage))
    }

    /// Compare one conversation's fresh impact with its original interruption consent.
    pub(super) fn uncovered_interruption(&self, current: &SessionImpact) -> Option<String> {
        if self.policy != Policy::Interrupt {
            return Some("the confirmed update does not interrupt".into());
        }
        let Some(previous) = self
            .sessions
            .iter()
            .find(|previous| previous.id == current.id && previous.kind == SessionKind::NativeChat)
        else {
            return Some("the chat was not reviewed".into());
        };
        self.session_consent_gap(previous, current, Stage::Confirmed)
    }

    fn session_consent_gap(
        &self,
        previous: &SessionImpact,
        current: &SessionImpact,
        stage: Stage,
    ) -> Option<String> {
        let title = &current.title;
        let permitted: BTreeSet<_> = previous
            .interrupted_subagents
            .iter()
            .map(String::as_str)
            .collect();
        // Never tasks the person was told the update waits for.
        // Once that wait ends, the row is a plain interruption,
        // so a task its turn starts later is stopped with it.
        let stops_with_turn = stage == Stage::Confirmed
            && self.policy == Policy::Interrupt
            && current.disposition == Disposition::Interrupted
            && previous.reason != SessionCause::BackgroundUnstoppable;
        // A wait for background tasks says the update then
        // interrupts the turn. Suspending an agent's run instead
        // is that interruption, keeping the run's queue, so once
        // confirmed its warning may come back as those tasks end.
        let suspends_after_wait = stage == Stage::Confirmed
            && self.policy == Policy::Interrupt
            && previous.reason == SessionCause::BackgroundUnstoppable
            && matches!(
                current.reason,
                SessionCause::AgentRunUnconfirmed { queued_prompts }
                    if queued_prompts != QueuedPrompts::Withdrawable
            );
        let permitted_disposition = previous.disposition == current.disposition
            // Waiting authorizes the wait's own end: resuming
            // or, for a provider that outlives the update,
            // continuing. Never an interruption.
            || (previous.disposition == Disposition::WaitsForIdle
                && matches!(
                    current.disposition,
                    Disposition::Resumes | Disposition::Continues
                ))
            // Input can still be on its way to a terminal. Waiting for
            // it requires no new answer. If a turn remains afterward,
            // a review that only showed the input wait cannot stop it.
            || (previous.disposition != Disposition::Blocked
                && current.wait_reason() == Some(WaitReason::TerminalInput)
                && current.disposition == Disposition::WaitsForIdle)
            // The interruption the person chose, once the
            // background agents it waited for have ended.
            || (self.policy == Policy::Interrupt
                && previous.disposition == Disposition::WaitsForIdle
                && previous.reason == SessionCause::BackgroundUnstoppable
                && current.disposition == Disposition::Interrupted)
            // Interrupting authorizes stopping a turn that
            // ends before the update or starts after the
            // review, to resume after it: the same
            // conversation, with no background task beyond
            // those reviewed and no new warning above.
            || (self.policy == Policy::Interrupt
                && matches!(
                    (previous.disposition, current.disposition),
                    (Disposition::Interrupted, Disposition::Resumes)
                        | (Disposition::Resumes, Disposition::Interrupted)
                ))
            // Once confirmed, a conversation the update
            // would interrupt can be left with background
            // agents nothing it sends stops: its turn ended
            // first, or the source suspends the agent's run
            // it held. The update waits for them instead,
            // as the review would have said, and nothing
            // more is stopped than the person agreed to.
            || (stage == Stage::Confirmed
                && self.policy == Policy::Interrupt
                && matches!(
                    previous.disposition,
                    Disposition::Interrupted | Disposition::Resumes
                )
                && current.disposition == Disposition::WaitsForIdle
                && current.reason == SessionCause::BackgroundUnstoppable);
        if previous.identity != current.identity {
            Some(format!("{title} is no longer the process reviewed"))
        } else if !(previous.permits_agent_run_warning(current, self.policy) || suspends_after_wait)
        {
            Some(format!(
                "{title}'s warning changed from \"{}\" to \"{}\"",
                previous.reason, current.reason
            ))
        } else if !(stops_with_turn
            || current
                .interrupted_subagents
                .iter()
                .all(|id| permitted.contains(id.as_str())))
        {
            Some(format!(
                "{title} has background tasks beyond those reviewed"
            ))
        } else if previous.input_only_consent()
            && (current.disposition == Disposition::Interrupted
                || (self.policy == Policy::Interrupt
                    && current.reason == SessionCause::BackgroundUnstoppable))
            || !permitted_disposition
        {
            let now = current.review();
            Some(format!(
                "{title} went from \"{}\" to \"{}\": {}",
                previous.review().label(),
                now.label(),
                if now.already_stopped {
                    now.reason.as_str()
                } else {
                    current.reason.as_str()
                }
            ))
        } else {
            None
        }
    }
}

/// How many conversations a summary of a waiting update names; the rest are
/// counted.
const FINISHING_NAMED: usize = 3;

/// Something a confirmed update still waits for, named as the review names
/// it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Waiting {
    pub id: TerminalId,
    pub name: String,
    /// A terminal whose input has yet to reach its program, rather than a
    /// conversation's turn.
    pub terminal: bool,
}

/// "1 chat still finishing", "2 terminals still delivering input", or
/// both, joined: what a confirmed update waits for, counted. `None` when it
/// waits for nothing.
pub fn waiting_label(conversations: usize, terminals: usize) -> Option<String> {
    let conversations = match conversations {
        0 => None,
        1 => Some("1 chat still finishing".to_owned()),
        count => Some(format!("{count} chats still finishing")),
    };
    let terminals = match terminals {
        0 => None,
        1 => Some("1 terminal still delivering input".to_owned()),
        count => Some(format!("{count} terminals still delivering input")),
    };
    match (conversations, terminals) {
        (Some(conversations), Some(terminals)) => Some(format!("{conversations} and {terminals}")),
        (conversations, terminals) => conversations.or(terminals),
    }
}

/// "1 chat still finishing: Fix login", "4 chats still finishing: A, B, C
/// and 1 more", for what a confirmed update waits for, in order, counted as
/// [`waiting_label`] counts it. `None` when there is nothing.
pub fn finishing_summary<'a>(waiting: impl IntoIterator<Item = &'a Waiting>) -> Option<String> {
    let waiting: Vec<_> = waiting.into_iter().collect();
    let terminals = waiting.iter().filter(|item| item.terminal).count();
    let label = waiting_label(waiting.len() - terminals, terminals)?;
    let mut named = waiting
        .iter()
        .take(FINISHING_NAMED)
        .map(|item| item.name.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    if waiting.len() > FINISHING_NAMED {
        named.push_str(&format!(" and {} more", waiting.len() - FINISHING_NAMED));
    }
    Some(format!("{label}: {named}"))
}

/// Why a reviewed update was not installed: what its preview said had to be
/// resolved by hand when the review was closed. The job keeps it, so whoever
/// reads the outcome later sees those reasons rather than a cancellation.
///
/// Titles and reasons are the review's own safe presentation, never a
/// source's free-form diagnostics.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Refusal {
    pub sessions: Vec<RefusedSession>,
    /// Reasons that belong to no one session, such as agent launches that
    /// must settle first.
    pub blockers: Vec<String>,
    /// Nobody closed the review; it expired while these still held it back.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub expired: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefusedSession {
    pub title: String,
    pub reason: String,
}

/// Separates an update outcome's summary from its details, as every reader
/// of the job's message expects.
const DETAILS_LABEL: &str = " Details: ";

impl Refusal {
    /// "1 chat or terminal needs attention", or "2 chats and terminals need
    /// attention and other work must finish first".
    pub fn summary(&self) -> String {
        self.told(
            ("needs", "need"),
            "other work must finish first",
            "the review expired",
        )
    }

    /// The summary once the attempt is over: what held it back then may be
    /// settled by the time someone reads it.
    pub fn past_summary(&self) -> String {
        self.told(
            ("needed", "needed"),
            "other work had to finish first",
            "nobody answered its review",
        )
    }

    fn told(&self, (one, several): (&str, &str), work: &str, expired: &str) -> String {
        let sessions = match self.sessions.len() {
            0 => None,
            1 => Some(format!("1 chat or terminal {one} attention")),
            count => Some(format!("{count} chats and terminals {several} attention")),
        };
        let work = (!self.blockers.is_empty()).then_some(work);
        let held = match (sessions, work) {
            (Some(sessions), Some(work)) => format!("{sessions} and {work}"),
            (Some(sessions), None) => sessions,
            (None, work) => work.unwrap_or_default().to_owned(),
        };
        if self.expired {
            format!("{expired} while {held}")
        } else {
            held
        }
    }

    /// Each reason on its own line of a notice's details.
    pub fn details(&self) -> Vec<String> {
        self.sessions
            .iter()
            .map(|session| format!("{}: {}", session.title, session.reason))
            .chain(self.blockers.iter().cloned())
            .collect()
    }

    /// What the CLI prints: the summary, then each reason on its own line.
    pub fn report(&self) -> String {
        let mut report = format!("Update not installed: {}.", self.summary());
        for detail in self.details() {
            report.push_str("\n  ");
            report.push_str(&detail);
        }
        report
    }

    /// The job's message: the summary, then every reason after the details
    /// label, so a reader that predates `refusal` still shows them.
    pub fn message(&self) -> String {
        let details = self
            .details()
            .iter()
            .map(|detail| detail.trim_end_matches('.').to_owned())
            .collect::<Vec<_>>()
            .join("; ");
        format!(
            "Update not installed: {}.{DETAILS_LABEL}{details}.",
            self.summary()
        )
    }
}

/// "its background task" or "its 3 background tasks", as a review says what
/// an interruption stops.
pub(crate) fn its_background_tasks(tasks: usize) -> String {
    match tasks {
        1 => "its background task".into(),
        tasks => format!("its {tasks} background tasks"),
    }
}

fn generic_blocked_reason(kind: SessionKind) -> &'static str {
    match kind {
        SessionKind::Terminal => {
            "Its terminal could not be prepared for this update. Let its work finish, then try again; close the terminal if the problem continues."
        }
        SessionKind::NativeChat => {
            "Its chat could not be prepared for this update. Let its work finish, then try again; close the chat if the problem continues."
        }
    }
}

/// Map known source-daemon blocker details into concise, safe user-facing
/// explanations. Unknown free-form diagnostics return `None` so transport
/// errors, paths, or internal identifiers never leak into reviews or refusals.
fn known_detail_reason(detail: &str) -> Option<&'static str> {
    let normalized: String = detail.split_whitespace().collect::<Vec<_>>().join(" ");
    let lower = normalized.to_ascii_lowercase();
    if lower.contains("still active and has not recorded a resume id") {
        return Some("Its chat is still active and has not recorded a resume ID yet.");
    }
    if lower.contains("no exact resumable provider identity")
        || lower.contains("no exact resumable conversation")
    {
        return Some("Its chat has no recorded resume ID yet.");
    }
    if lower.contains("execution environment cannot survive daemon upgrade") {
        return Some("Its account or environment settings cannot be carried across this update.");
    }
    if lower.contains("continuity evidence is inconsistent")
        || lower.contains("confirmed identity is inconsistent")
        || lower.contains("source recipe is inconsistent")
        || lower.contains("terminal ownership is inconsistent")
    {
        return Some("Its saved state is out of sync with the running agent.");
    }
    if lower.contains("paired codex terminal ownership changed")
        || lower.contains("paired codex chat has no confirmed source process")
        || lower.contains("exact paired terminal owner changed")
    {
        return Some("Its paired terminal state could not be confirmed.");
    }
    if lower.contains("cannot preserve its live process through this update") {
        return Some("Its running processes cannot be preserved through this update.");
    }
    if lower.contains("working directory")
        && (lower.contains("no longer exists")
            || lower.contains("does not exist")
            || lower.contains("unavailable"))
    {
        return Some("Its working directory is no longer available.");
    }
    None
}

fn capitalized(text: &str) -> String {
    let mut chars = text.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(chars).collect()
    })
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::model::{BootId, HostIncarnation, HostSessionId, HostSessionProof};

    #[test]
    fn session_causes_read_and_write_the_legacy_string_in_reviews_and_on_the_wire() {
        for (text, cause) in [
            (QUEUED_MESSAGES, SessionCause::PendingDelivery),
            (PROVIDER_ENDED, SessionCause::ProviderEnded),
            (STOPPED_WITH_UNSETTLED_WORK, SessionCause::UnsettledProvider),
            (BACKGROUND_UNSTOPPABLE, SessionCause::BackgroundUnstoppable),
            (
                AGENT_RUN_UNCONFIRMED,
                SessionCause::AgentRunUnconfirmed {
                    queued_prompts: QueuedPrompts::None,
                },
            ),
            (
                AGENT_RUN_UNCONFIRMED_WITH_QUEUE,
                SessionCause::AgentRunUnconfirmed {
                    queued_prompts: QueuedPrompts::Withdrawable,
                },
            ),
            (
                AGENT_RUN_SUSPENDED_WITH_QUEUE,
                SessionCause::AgentRunUnconfirmed {
                    queued_prompts: QueuedPrompts::Kept,
                },
            ),
            (
                AGENT_RUN_CONTINUES,
                SessionCause::AgentRunUnconfirmed {
                    queued_prompts: QueuedPrompts::Continues,
                },
            ),
            (
                AGENT_RUN_CONTINUES_WITH_QUEUE,
                SessionCause::AgentRunUnconfirmed {
                    queued_prompts: QueuedPrompts::ContinuesWithQueue,
                },
            ),
            (TERMINAL_INPUT_SETTLING, SessionCause::TerminalInputSettling),
            (
                DETACHED_WORK_CANNOT_CARRY,
                SessionCause::DetachedWorkCannotCarry,
            ),
            (
                "Idle conversation cannot be carried: Account settings changed",
                SessionCause::idle_cannot_carry("Account settings changed"),
            ),
            (
                "an old diagnostic",
                SessionCause::Detail("an old diagnostic".into()),
            ),
        ] {
            let legacy_wire = postcard::to_allocvec(text).unwrap();
            assert_eq!(
                postcard::from_bytes::<SessionCause>(&legacy_wire).unwrap(),
                cause
            );
            assert_eq!(postcard::to_allocvec(&cause).unwrap(), legacy_wire);

            let legacy_json = serde_json::to_string(text).unwrap();
            assert_eq!(
                serde_json::from_str::<SessionCause>(&legacy_json).unwrap(),
                cause
            );
            assert_eq!(serde_json::to_string(&cause).unwrap(), legacy_json);
        }
    }

    #[test]
    fn blocked_detail_surfaces_concise_causes_without_leaking_transport_diagnostics() {
        let mut session = waiting().sessions.remove(0);
        session.disposition = Disposition::Blocked;

        session.reason = SessionCause::Detail(
            "Native execution environment cannot survive daemon upgrade without losing selected credentials or account settings.".into(),
        );
        assert_eq!(
            session.review().reason,
            "Its account or environment settings cannot be carried across this update."
        );

        session.reason =
            SessionCause::Detail("Upgrade native continuity evidence is inconsistent".into());
        assert_eq!(
            session.review().reason,
            "Its saved state is out of sync with the running agent."
        );

        session.reason =
            SessionCause::Detail("Upgrade native terminal ownership is inconsistent".into());
        assert_eq!(
            session.review().reason,
            "Its saved state is out of sync with the running agent."
        );

        session.reason = SessionCause::Detail("Its working directory no longer exists".into());
        assert_eq!(
            session.review().reason,
            "Its working directory is no longer available."
        );

        session.reason =
            SessionCause::idle_cannot_carry("Native chat has no exact resumable provider identity");
        assert_eq!(
            session.review().reason,
            "Its chat has no recorded resume ID yet. You can close or park this idle chat to continue updating."
        );

        // Unknown IdleCannotCarry fallback must use idle-appropriate wording
        // (never telling the user to "Let its work finish").
        session.reason = SessionCause::idle_cannot_carry("Source protocol transport failed");
        let idle_fallback = session.review().reason;
        assert!(!idle_fallback.contains("transport"), "{idle_fallback}");
        assert!(
            !idle_fallback.contains("Let its work finish"),
            "{idle_fallback}"
        );
        assert!(idle_fallback.contains("close or park"), "{idle_fallback}");

        // Unknown free-form diagnostics never reach the review or refusal.
        for raw in [
            "socket /run/private/token refused",
            "Source protocol transport failed",
            "Cannot join existing Codex daemon",
        ] {
            session.reason = SessionCause::Detail(raw.into());
            let sanitized = session.review().reason;
            assert_eq!(sanitized, generic_blocked_reason(SessionKind::NativeChat));
        }
    }

    #[test]
    fn parkable_idle_classification_protects_live_work_and_blockers() {
        let mut daemon = waiting();
        daemon.sessions[0].disposition = Disposition::Blocked;
        daemon.sessions[0].reason =
            SessionCause::idle_cannot_carry("Native chat has no exact resumable provider identity");
        assert!(daemon.parkable_idle_only());
        assert_eq!(
            daemon.park_idle_action_label().as_deref(),
            Some("Update anyway (park 1 idle chat)")
        );
        let first_digest = daemon.parkable_idle_digest().expect("digest for 1 idle");

        let mut second = daemon.sessions[0].clone();
        second.id = TerminalId::new();
        second.reason =
            SessionCause::idle_cannot_carry("Upgrade native source recipe is inconsistent");
        daemon.sessions.push(second);
        assert!(daemon.parkable_idle_only());
        assert_eq!(
            daemon.park_idle_action_label().as_deref(),
            Some("Update anyway (park 2 idle chats)")
        );
        assert_ne!(
            daemon.parkable_idle_digest().as_deref(),
            Some(first_digest.as_str())
        );

        // Legacy UnrecordedConversation (from v0.2.15) must stay non-parkable
        // because older daemons emit it even for busy/queued conversations.
        let mut legacy_unrecorded = daemon.clone();
        legacy_unrecorded.sessions[0].reason = SessionCause::UnrecordedConversation;
        assert!(!legacy_unrecorded.sessions[0].is_parkable_idle());
        assert!(!legacy_unrecorded.parkable_idle_only());

        // Another conversation whose active turn would be interrupted under
        // Policy::Interrupt must block park-idle-only classification.
        let mut with_interrupted = daemon.clone();
        let mut active = waiting().sessions.remove(0);
        active.id = TerminalId::new();
        active.disposition = Disposition::Interrupted;
        with_interrupted.sessions.push(active);
        assert!(!with_interrupted.parkable_idle_only());
        assert!(with_interrupted.parkable_idle_digest().is_none());

        // A live blocked terminal, daemon blocker, unsettled provider, or
        // active detail reason must never be classified as idle-parkable-only.
        let mut with_blocker = daemon.clone();
        with_blocker
            .blockers
            .push("Wait for starting sessions to finish opening.".into());
        assert!(!with_blocker.parkable_idle_only());
        assert!(with_blocker.parkable_idle_digest().is_none());

        let mut with_live_terminal = daemon.clone();
        let mut terminal = carried_terminal().sessions.remove(0);
        terminal.disposition = Disposition::Blocked;
        terminal.reason = SessionCause::TerminalCannotCarry;
        with_live_terminal.sessions.push(terminal);
        assert!(!with_live_terminal.parkable_idle_only());

        let mut with_unsettled = daemon.clone();
        with_unsettled.sessions[0].reason = SessionCause::UnsettledProvider;
        assert!(!with_unsettled.parkable_idle_only());

        let mut with_active_detail = daemon.clone();
        with_active_detail.sessions[0].reason =
            SessionCause::Detail("Its conversation is still active.".into());
        assert!(!with_active_detail.parkable_idle_only());

        let mut with_subagent = daemon.clone();
        with_subagent.sessions[0]
            .interrupted_subagents
            .push("subagent-1".into());
        assert!(!with_subagent.parkable_idle_only());
    }

    pub(in crate::update) fn waiting() -> DaemonImpact {
        DaemonImpact {
            capability: ShutdownCapability {
                proof: HostSessionProof {
                    host_session_id: HostSessionId::new("host"),
                    boot_id: BootId::new("boot"),
                    host_incarnation: HostIncarnation::new("daemon"),
                },
                token: "one".into(),
                inventory_generation: 1,
                live_terminals: 1,
                background_subagents: 0,
                background_identity: String::new(),
                expires_at_unix_ms: 100,
            },
            policy: Policy::WhenIdle,
            sessions: vec![SessionImpact {
                id: TerminalId::new(),
                kind: SessionKind::NativeChat,
                title: "Claude".into(),
                identity: "exact-owned-conversation".into(),
                disposition: Disposition::WaitsForIdle,
                reason: "Finishing its turn".into(),
                paired_input_pending: false,
                input_only_consent: None,
                interrupted_subagents: Vec::new(),
            }],
            blockers: vec![],
        }
    }

    fn carried_terminal() -> DaemonImpact {
        let mut impact = waiting();
        impact.policy = Policy::Interrupt;
        impact.sessions[0].kind = SessionKind::Terminal;
        impact.sessions[0].title = "zsh".into();
        impact.sessions[0].disposition = Disposition::Continues;
        impact.sessions[0].reason = "The terminal and its running processes stay alive.".into();
        impact
    }

    #[test]
    fn a_carried_terminal_waits_for_its_input_without_a_new_answer_and_then_continues() {
        let confirmed = carried_terminal();
        let mut settling = confirmed.clone();
        settling.sessions[0].disposition = Disposition::WaitsForIdle;
        settling.sessions[0].reason = SessionCause::TerminalInputSettling;
        // Waiting stops nothing, so neither the open review nor the
        // confirmed update has to be answered again.
        assert!(confirmed.preserves_consent(&settling));
        assert!(confirmed.covers(&settling));
        assert!(settling.settling_terminal_input());
        assert!(!settling.ready() && !settling.blocked());
        assert_eq!(
            settling.sessions[0].wait_reason(),
            Some(WaitReason::TerminalInput)
        );
        let review = settling.sessions[0].review();
        assert!(
            review.reason.contains("hasn't reached its program yet"),
            "{}",
            review.reason
        );
        assert!(
            review.reason.contains("Cancel the update"),
            "{}",
            review.reason
        );
        assert!(!review.warns_about_agent_run);
        // Once its program has read the input, it continues as reviewed.
        assert!(settling.covers(&confirmed) && settling.preserves_consent(&confirmed));
        assert!(confirmed.ready());
        // Nothing else stands in for that wait.
        let mut stopped = settling.clone();
        stopped.sessions[0].disposition = Disposition::Blocked;
        assert!(!confirmed.preserves_consent(&stopped) && !confirmed.covers(&stopped));
        let mut detail = settling.clone();
        detail.sessions[0].reason = "Something an older source says".into();
        assert!(!confirmed.preserves_consent(&detail) && !confirmed.covers(&detail));
        assert!(!detail.settling_terminal_input());
        let mut owner = settling.clone();
        owner.sessions[0].identity = "another-terminal".into();
        assert!(!confirmed.covers(&owner));
        let mut blocked = settling.clone();
        blocked
            .blockers
            .push("Wait for starting sessions to finish opening.".into());
        assert!(!blocked.settling_terminal_input());
    }

    #[test]
    fn waiting_for_paired_input_does_not_approve_interrupting_the_conversation() {
        let mut active = waiting();
        active.policy = Policy::Interrupt;
        active.sessions[0].disposition = Disposition::Interrupted;
        let mut settling = active.clone();
        settling.sessions[0].disposition = Disposition::WaitsForIdle;
        settling.sessions[0].reason = SessionCause::TerminalInputSettling;
        assert!(active.preserves_consent(&settling) && active.covers(&settling));
        assert!(settling.settling_terminal_input());
        assert_eq!(
            settling.sessions[0].wait_reason(),
            Some(WaitReason::TerminalInput)
        );
        assert!(!settling.preserves_consent(&active) && !settling.covers(&active));
        active.sessions[0].disposition = Disposition::Resumes;
        assert!(settling.preserves_consent(&active) && settling.covers(&active));
    }

    #[test]
    fn paired_input_keeps_the_legacy_wire_layout_and_separate_wait_row() {
        #[derive(Serialize, Deserialize)]
        struct LegacyImpact {
            capability: ShutdownCapability,
            policy: Policy,
            sessions: Vec<LegacySessionImpact>,
            blockers: Vec<String>,
        }

        #[derive(Serialize, Deserialize)]
        struct LegacySessionImpact {
            id: TerminalId,
            kind: SessionKind,
            title: String,
            identity: String,
            disposition: Disposition,
            reason: String,
            interrupted_subagents: Vec<String>,
        }

        let mut impact = waiting();
        let mut standalone = carried_terminal().sessions.remove(0);
        standalone.disposition = Disposition::WaitsForIdle;
        standalone.reason = SessionCause::TerminalInputSettling;
        impact.sessions.push(standalone);
        let legacy = LegacyImpact {
            capability: impact.capability.clone(),
            policy: impact.policy,
            sessions: impact
                .sessions
                .iter()
                .map(|session| LegacySessionImpact {
                    id: session.id,
                    kind: session.kind,
                    title: session.title.clone(),
                    identity: session.identity.clone(),
                    disposition: session.disposition,
                    reason: session.reason.to_string(),
                    interrupted_subagents: session.interrupted_subagents.clone(),
                })
                .collect(),
            blockers: impact.blockers.clone(),
        };
        assert_eq!(
            postcard::to_stdvec(&legacy).unwrap(),
            postcard::to_stdvec(&impact).unwrap()
        );
        assert_eq!(
            postcard::from_bytes::<DaemonImpact>(&postcard::to_stdvec(&legacy).unwrap()).unwrap(),
            impact
        );

        let chat = &mut impact.sessions[0];
        chat.disposition = Disposition::Interrupted;
        chat.reason = SessionCause::AgentRunUnconfirmed {
            queued_prompts: QueuedPrompts::ContinuesWithQueue,
        };
        chat.interrupted_subagents = vec!["review-agent".into()];
        chat.paired_input_pending = true;
        chat.input_only_consent = Some(true);
        let wire = postcard::to_stdvec(&impact).unwrap();
        let legacy: LegacyImpact = postcard::from_bytes(&wire).unwrap();
        assert_eq!(legacy.sessions.len(), 3);
        assert_eq!(
            legacy.sessions[0].disposition,
            impact.sessions[0].disposition
        );
        assert_eq!(
            legacy.sessions[0].reason,
            impact.sessions[0].reason.as_str()
        );
        assert_eq!(
            legacy.sessions[0].interrupted_subagents,
            impact.sessions[0].interrupted_subagents
        );
        assert_eq!(legacy.sessions[2].id, impact.sessions[0].id);
        assert_eq!(legacy.sessions[2].kind, SessionKind::Terminal);
        assert_eq!(legacy.sessions[2].disposition, Disposition::WaitsForIdle);
        assert_eq!(legacy.sessions[2].reason, TERMINAL_INPUT_SETTLING);
        assert_eq!(postcard::to_stdvec(&legacy).unwrap(), wire);

        impact.sessions[0].input_only_consent = None;
        assert_eq!(postcard::from_bytes::<DaemonImpact>(&wire).unwrap(), impact);
        let saved = serde_json::to_vec(&impact).unwrap();
        assert_eq!(
            serde_json::from_slice::<DaemonImpact>(&saved).unwrap(),
            impact
        );
    }

    #[test]
    fn a_waiting_summary_counts_terminals_apart_from_turns() {
        let item = |name: &str, terminal| Waiting {
            id: TerminalId::new(),
            name: name.into(),
            terminal,
        };
        assert_eq!(finishing_summary(&[]), None);
        assert_eq!(
            finishing_summary(&[item("Fix login", false)]).unwrap(),
            "1 chat still finishing: Fix login"
        );
        assert_eq!(
            finishing_summary(&[item("zsh", true)]).unwrap(),
            "1 terminal still delivering input: zsh"
        );
        assert_eq!(
            finishing_summary(&[
                item("A", false),
                item("B", false),
                item("zsh", true),
                item("C", false)
            ])
            .unwrap(),
            "3 chats still finishing and 1 terminal still delivering input: A, B, zsh and 1 more"
        );
        assert_eq!(
            waiting_label(0, 2).unwrap(),
            "2 terminals still delivering input"
        );
        assert_eq!(waiting_label(0, 0), None);
    }

    #[test]
    fn waiting_consent_survives_idle_and_capability_renewal_but_not_changed_owners() {
        let confirmed = waiting();
        let mut current = confirmed.clone();
        current.capability.token = "renewed".into();
        current.capability.expires_at_unix_ms = 200;
        current.sessions[0].disposition = Disposition::Resumes;
        assert!(confirmed.preserves_consent(&current));
        assert!(current.ready());
        current.sessions[0].identity = "another-conversation".into();
        assert!(!confirmed.preserves_consent(&current));
        current = confirmed.clone();
        current.sessions[0].disposition = Disposition::Interrupted;
        assert!(!confirmed.preserves_consent(&current));
        current = confirmed.clone();
        current.capability.proof.host_incarnation = HostIncarnation::new("replacement");
        assert!(!confirmed.preserves_consent(&current));
    }

    #[test]
    fn a_reviewed_wait_may_end_by_continuing_under_either_policy_but_never_by_interrupting() {
        for policy in [Policy::WhenIdle, Policy::Interrupt] {
            let mut confirmed = waiting();
            confirmed.policy = policy;
            for settled in [Disposition::Resumes, Disposition::Continues] {
                let mut current = confirmed.clone();
                current.sessions[0].disposition = settled;
                assert!(
                    confirmed.preserves_consent(&current),
                    "{policy:?} {settled:?}"
                );
                assert!(
                    !current.preserves_consent(&confirmed),
                    "new queued work needs another review"
                );
            }
            let mut current = confirmed.clone();
            current.sessions[0].disposition = Disposition::Interrupted;
            assert!(!confirmed.preserves_consent(&current));
        }
    }

    #[test]
    fn interruption_consent_cannot_expand_to_new_background_tasks() {
        let mut confirmed = waiting();
        confirmed.policy = Policy::Interrupt;
        confirmed.sessions[0].disposition = Disposition::Interrupted;
        confirmed.sessions[0].interrupted_subagents = vec!["first".into(), "second".into()];
        let mut current = confirmed.clone();
        current.sessions[0].interrupted_subagents.remove(0);
        assert!(
            confirmed.preserves_consent(&current),
            "a completed task reduces impact"
        );
        current.sessions[0]
            .interrupted_subagents
            .push("replacement".into());
        assert!(
            !confirmed.preserves_consent(&current),
            "same count is not the same work"
        );
        current = confirmed.clone();
        current.sessions[0]
            .interrupted_subagents
            .push("third".into());
        assert!(!confirmed.preserves_consent(&current));
        assert!(
            confirmed.covers(&current),
            "once confirmed, the interrupted turn takes the tasks it started with it"
        );
        current.sessions[0].identity.push_str(" replacement owner");
        assert!(!confirmed.covers(&current));
    }

    /// Only an interruption takes a conversation's later background tasks
    /// along; a wait, or a conversation the review left alone, does not.
    #[test]
    fn confirmed_interruption_covers_new_background_tasks_only_where_it_interrupts() {
        let mut confirmed = waiting();
        confirmed.policy = Policy::Interrupt;
        confirmed.sessions[0].disposition = Disposition::Resumes;
        let mut current = confirmed.clone();
        current.sessions[0].disposition = Disposition::Interrupted;
        current.sessions[0].interrupted_subagents = vec!["late".into()];
        assert!(!confirmed.preserves_consent(&current));
        assert!(
            confirmed.covers(&current),
            "a turn its provider started after confirmation is stopped with its tasks"
        );
        current.sessions[0].disposition = Disposition::WaitsForIdle;
        assert!(!confirmed.covers(&current));
        let mut waits = confirmed.clone();
        waits.policy = Policy::WhenIdle;
        waits.sessions[0].disposition = Disposition::WaitsForIdle;
        let mut interrupted = waits.clone();
        interrupted.sessions[0].disposition = Disposition::Interrupted;
        interrupted.sessions[0].interrupted_subagents = vec!["late".into()];
        assert!(!waits.covers(&interrupted));
    }

    #[test]
    fn a_wait_for_background_tasks_says_what_it_holds_and_for_how_long() {
        let mut daemon = waiting();
        assert_eq!(daemon.task_wait_notice(), None);
        assert_eq!(daemon.sessions[0].review().label(), "Waits for idle");

        daemon.policy = Policy::Interrupt;
        daemon.sessions[0].reason = SessionCause::BackgroundUnstoppable;
        assert_eq!(daemon.sessions[0].review().label(), "Waits for tasks");
        assert_eq!(
            daemon.task_wait_notice().unwrap(),
            "The update can't start until the background tasks it's waiting for have finished. If they're still running after 2 hours, it gives up."
        );

        let mut interrupted = waiting().sessions.remove(0);
        interrupted.id = TerminalId::new();
        interrupted.disposition = Disposition::Interrupted;
        daemon.sessions.push(interrupted);
        assert_eq!(
            daemon.task_wait_notice().unwrap(),
            "Nothing is interrupted until the background tasks this update is waiting for have finished. If they're still running after 2 hours, the update gives up without interrupting anything."
        );
        // An update held back isn't waiting for anything yet.
        daemon.sessions[1].disposition = Disposition::Blocked;
        assert_eq!(daemon.task_wait_notice(), None);
    }

    /// A conversation reviewed as waiting because nothing can stop its
    /// background tasks is interrupted once they end, as the person chose.
    #[test]
    fn an_unstoppable_wait_may_become_the_chosen_interruption() {
        let mut confirmed = waiting();
        confirmed.policy = Policy::Interrupt;
        confirmed.sessions[0].reason = SessionCause::BackgroundUnstoppable;
        let mut current = confirmed.clone();
        current.sessions[0].disposition = Disposition::Interrupted;
        assert!(confirmed.preserves_consent(&current));
        assert!(confirmed.covers(&current));
        confirmed.policy = Policy::WhenIdle;
        current.policy = Policy::WhenIdle;
        assert!(!confirmed.preserves_consent(&current));
        assert!(!confirmed.covers(&current));
    }

    /// After confirmation, an interrupted conversation whose turn ended
    /// before its background tasks did, where nothing the update sends stops
    /// them, is waited for instead of refusing the update. Before it, the
    /// review must say so; and a wait never stands in for any other cause.
    #[test]
    fn a_confirmed_interruption_may_become_a_wait_for_unstoppable_background_tasks() {
        let mut confirmed = waiting();
        confirmed.policy = Policy::Interrupt;
        let mut current = confirmed.clone();
        current.sessions[0].disposition = Disposition::WaitsForIdle;
        current.sessions[0].reason = SessionCause::BackgroundUnstoppable;
        for reviewed in [Disposition::Interrupted, Disposition::Resumes] {
            confirmed.sessions[0].disposition = reviewed;
            confirmed.sessions[0].reason = SessionCause::AgentRunUnconfirmed {
                queued_prompts: QueuedPrompts::Kept,
            };
            assert!(confirmed.covers(&current), "{reviewed:?}");
            assert!(!confirmed.preserves_consent(&current), "{reviewed:?}");
            let mut other = current.clone();
            other.sessions[0].reason = SessionCause::PendingDelivery;
            assert!(!confirmed.covers(&other), "{reviewed:?}");
            let mut replaced = current.clone();
            replaced.sessions[0].identity.push_str(" replacement owner");
            assert!(!confirmed.covers(&replaced), "{reviewed:?}");
            // Once the tasks end, the run it suspends is warned about again,
            // never with a harsher warning about its queue.
            for (queued_prompts, covered) in [
                (QueuedPrompts::Continues, true),
                (QueuedPrompts::ContinuesWithQueue, true),
                (QueuedPrompts::Kept, true),
                (QueuedPrompts::None, true),
                (QueuedPrompts::Withdrawable, false),
            ] {
                let mut back = confirmed.clone();
                back.sessions[0].reason = SessionCause::AgentRunUnconfirmed { queued_prompts };
                assert_eq!(current.covers(&back), covered, "{queued_prompts:?}");
                assert!(!current.preserves_consent(&back), "{queued_prompts:?}");
            }
        }
        confirmed.policy = Policy::WhenIdle;
        current.policy = Policy::WhenIdle;
        assert!(!confirmed.covers(&current));
    }

    #[test]
    fn interruption_consent_survives_settlement_only_for_the_same_conversation() {
        let mut confirmed = waiting();
        confirmed.policy = Policy::Interrupt;
        confirmed.sessions[0].disposition = Disposition::Interrupted;
        let mut settled = confirmed.clone();
        settled.sessions[0].disposition = Disposition::Resumes;
        assert!(confirmed.preserves_consent(&settled));
        assert!(
            settled.preserves_consent(&confirmed),
            "a turn the same conversation starts after the review is stopped to resume too"
        );
        let mut tasks = confirmed.clone();
        tasks.sessions[0].interrupted_subagents = vec!["background".into()];
        assert!(
            !settled.preserves_consent(&tasks),
            "a late turn's background tasks were never reviewed"
        );
        settled.sessions[0].identity.push_str(" replacement owner");
        assert!(!confirmed.preserves_consent(&settled));
        assert!(!settled.preserves_consent(&confirmed));
    }

    #[test]
    fn consent_covers_only_the_agent_run_warning_shown_for_update_now() {
        let mut ordinary = waiting();
        ordinary.policy = Policy::Interrupt;
        ordinary.sessions[0].disposition = Disposition::Interrupted;
        let mut run = ordinary.clone();
        run.sessions[0].reason = SessionCause::AgentRunUnconfirmed {
            queued_prompts: QueuedPrompts::None,
        };
        let mut queued = run.clone();
        queued.sessions[0].reason = SessionCause::AgentRunUnconfirmed {
            queued_prompts: QueuedPrompts::Withdrawable,
        };

        let mut kept = run.clone();
        kept.sessions[0].reason = SessionCause::AgentRunUnconfirmed {
            queued_prompts: QueuedPrompts::Kept,
        };

        let mut continues = run.clone();
        continues.sessions[0].reason = SessionCause::AgentRunUnconfirmed {
            queued_prompts: QueuedPrompts::Continues,
        };

        let ordinary = preview_with_daemon(ordinary);
        let run = preview_with_daemon(run);
        let kept = preview_with_daemon(kept);
        let continues = preview_with_daemon(continues);
        let mut continues_with_queue = continues.clone();
        continues_with_queue.daemon.as_mut().unwrap().sessions[0].reason =
            SessionCause::AgentRunUnconfirmed {
                queued_prompts: QueuedPrompts::ContinuesWithQueue,
            };
        // A run that carries on after the update still had its turn stopped,
        // and is no cover for one that ends as stopped, nor, without a queue,
        // for a queue.
        assert!(!ordinary.preserves_consent(&continues));
        assert!(!continues.preserves_consent(&run));
        assert!(run.preserves_consent(&continues));
        assert!(kept.preserves_consent(&continues));
        assert!(!continues.preserves_consent(&continues_with_queue));
        assert!(continues_with_queue.preserves_consent(&continues));
        assert!(!continues_with_queue.preserves_consent(&run));
        let mut queued = preview_with_daemon(queued);
        assert!(!ordinary.preserves_consent(&run));
        assert!(!run.preserves_consent(&queued));
        assert!(queued.preserves_consent(&run));
        assert!(run.preserves_consent(&ordinary));
        // A kept queue is news to someone warned only about the run, and no
        // cover for prompts the update could withdraw.
        assert!(!run.preserves_consent(&kept));
        assert!(kept.preserves_consent(&run));
        assert!(!kept.preserves_consent(&queued));
        assert!(queued.preserves_consent(&kept));

        // A person who chose to wait can keep waiting after a prompt queues.
        let mut still_working = run;
        for preview in [&mut still_working, &mut queued] {
            let daemon = preview.daemon.as_mut().unwrap();
            daemon.policy = Policy::WhenIdle;
            daemon.sessions[0].disposition = Disposition::WaitsForIdle;
        }
        assert!(still_working.preserves_consent(&queued));

        // The warning shown on a waiting row was about updating sooner.
        let waiting_with_queue = queued.clone();

        // Carrying the conversation does not guarantee the agent's result.
        for preview in [&mut still_working, &mut queued] {
            preview.daemon.as_mut().unwrap().sessions[0].disposition = Disposition::Continues;
        }
        assert!(!still_working.preserves_consent(&queued));
        assert!(!waiting_with_queue.preserves_consent(&queued));
        assert!(queued.preserves_consent(&still_working));
    }

    fn preview_with_daemon(daemon: DaemonImpact) -> Preview {
        Preview {
            candidate: Candidate {
                version: "2".into(),
                protocol: 166,
                digest: "verified".into(),
            },
            replaces_daemon: true,
            daemon: Some(daemon),
            from_version: "1".into(),
            windows: 1,
            stopped: Vec::new(),
            stopped_windows: Vec::new(),
            labels: Default::default(),
            editors: Vec::new(),
        }
    }

    #[test]
    fn preview_consent_survives_approved_activity_and_background_task_settlement() {
        for policy in [Policy::WhenIdle, Policy::Interrupt] {
            let mut daemon = waiting();
            daemon.policy = policy;
            if policy == Policy::Interrupt {
                daemon.sessions[0].disposition = Disposition::Interrupted;
            }
            daemon.sessions[0].interrupted_subagents = vec!["first".into(), "second".into()];
            let approved = preview_with_daemon(daemon);
            let mut reduced = approved.clone();
            reduced.daemon.as_mut().unwrap().sessions[0]
                .interrupted_subagents
                .remove(0);
            assert!(approved.preserves_consent(&reduced), "{policy:?}");
            assert!(!reduced.preserves_consent(&approved), "{policy:?}");
            let mut settled = reduced;
            let daemon = settled.daemon.as_mut().unwrap();
            daemon.capability.token = "renewed".into();
            daemon.capability.expires_at_unix_ms += 100;
            daemon.sessions[0].disposition = Disposition::Resumes;
            daemon.sessions[0].interrupted_subagents.clear();
            assert!(approved.preserves_consent(&settled), "{policy:?}");
            assert!(!settled.preserves_consent(&approved), "{policy:?}");
        }
    }

    /// A chat whose provider crashed is said to have stopped, not to restart,
    /// while the wire keeps the words older windows and updaters know.
    #[test]
    fn a_chat_whose_provider_already_stopped_is_not_said_to_restart() {
        let mut chat = waiting().sessions.remove(0);
        chat.disposition = Disposition::Resumes;
        assert_eq!(chat.review().label(), "Resumes");
        chat.reason = SessionCause::ProviderEnded;
        let review = chat.review();
        assert_eq!(review.label(), "Already stopped");
        assert_eq!(
            review.reason,
            "Its provider already stopped. The saved chat is kept."
        );
        let wire = serde_json::to_value(&chat).unwrap();
        assert_eq!(wire["disposition"], "resumes");
        assert_eq!(wire["reason"], PROVIDER_ENDED);
    }

    /// A provider that crashes while a confirmed update waits for its turn, or
    /// after the review of an idle chat, asks nothing again.
    #[test]
    fn a_provider_that_stops_after_the_review_stays_covered() {
        for reviewed in [Disposition::WaitsForIdle, Disposition::Resumes] {
            let mut approved = preview_with_daemon(waiting());
            approved.daemon.as_mut().unwrap().sessions[0].disposition = reviewed;
            let mut ended = approved.clone();
            let session = &mut ended.daemon.as_mut().unwrap().sessions[0];
            session.disposition = Disposition::Resumes;
            session.reason = SessionCause::ProviderEnded;
            assert_eq!(approved.uncovered(&ended), None, "{reviewed:?}");
            assert!(approved.preserves_consent(&ended), "{reviewed:?}");
        }
    }

    #[test]
    fn preview_activity_settlement_cannot_hide_changed_review_content_or_owners() {
        let approved = preview_with_daemon(waiting());
        let mut settled = approved.clone();
        settled.daemon.as_mut().unwrap().sessions[0].disposition = Disposition::Resumes;
        assert!(approved.preserves_consent(&settled));
        for change in [
            "title",
            "owner",
            "kind",
            "notice",
            "window",
            "saved outcome",
            "stop",
        ] {
            let mut changed = settled.clone();
            match change {
                "title" => changed.daemon.as_mut().unwrap().sessions[0]
                    .title
                    .push_str(" renamed"),
                "owner" => changed.daemon.as_mut().unwrap().sessions[0]
                    .identity
                    .push_str(" replaced"),
                "kind" => changed.daemon.as_mut().unwrap().sessions[0].kind = SessionKind::Terminal,
                "notice" => changed
                    .labels
                    .details
                    .notices
                    .push("A pending return to terminal needs attention.".into()),
                "window" => changed.windows += 1,
                "saved outcome" => {
                    let pane = changed.daemon.as_ref().unwrap().sessions[0].id;
                    changed.labels.details.panes.insert(
                        pane,
                        super::super::source_inspection::InspectedPane {
                            kind: SessionKind::NativeChat,
                            outcome: super::super::source_inspection::SavedOutcome::Resumes,
                            detail: "Its saved pane requires a new recovery step.".into(),
                        },
                    );
                }
                "stop" => {
                    changed
                        .stopped_windows
                        .push(super::super::source_inspection::StoppedWindow {
                            window: 1,
                            reason: "A saved window could not be read".into(),
                            recovery: "Its saved file stays as it is".into(),
                        })
                }
                _ => unreachable!(),
            }
            assert!(!approved.preserves_consent(&changed), "{change}");
        }
    }

    #[test]
    fn editor_census_is_backwards_compatible_and_does_not_expand_consent() {
        let before: Preview = serde_json::from_value(serde_json::json!({
            "candidate": { "version": "1.0", "protocol": 160, "digest": "verified" },
            "replaces_daemon": true,
            "daemon": null
        }))
        .unwrap();
        assert!(before.editors.is_empty());
        let mut after = before.clone();
        after.editors.push(crate::install_guard::EditorCompanion {
            name: "Ceditor".into(),
            version: Some("07e7efc5".into()),
            protocol: Some(127),
            pid: 42,
        });
        assert!(before.preserves_consent(&after));
        assert!(after.preserves_consent(&before));
        let roundtrip: Preview =
            serde_json::from_slice(&serde_json::to_vec(&after).unwrap()).unwrap();
        assert_eq!(after, roundtrip);
    }

    #[test]
    fn duplicate_inventory_and_changed_candidate_cannot_reuse_confirmation() {
        let mut previous = waiting();
        let mut additional = previous.sessions[0].clone();
        additional.id = TerminalId::new();
        previous.sessions.push(additional);
        let mut duplicated = previous.clone();
        duplicated.sessions[1] = duplicated.sessions[0].clone();
        assert!(!previous.preserves_consent(&duplicated));
        assert!(!duplicated.preserves_consent(&previous));
        let preview = Preview {
            from_version: String::new(),
            windows: 0,
            stopped: Vec::new(),
            stopped_windows: Vec::new(),
            labels: Default::default(),
            editors: Vec::new(),
            candidate: Candidate {
                version: "1.0.0".into(),
                protocol: 31,
                digest: "verified-bytes".into(),
            },
            replaces_daemon: true,
            daemon: Some(previous),
        };
        let mut changed = preview.clone();
        changed.candidate.digest = "different-local-build".into();
        assert!(!preview.preserves_consent(&changed));
    }
    #[test]
    fn stopped_outcomes_require_the_same_panes_windows_and_reasons() {
        use super::super::source_inspection::{StoppedKind, StoppedPane, StoppedWindow};
        let preview = Preview {
            editors: Vec::new(),
            candidate: Candidate {
                version: "2".into(),
                protocol: 160,
                digest: "same".into(),
            },
            replaces_daemon: false,
            daemon: None,
            from_version: "1".into(),
            windows: 2,
            stopped: vec![StoppedPane {
                pane: TerminalId::new(),
                kind: StoppedKind::Chat,
                label: "Review".into(),
                reason: "its conversation could not be confirmed".into(),
                recovery: "Press Resume in the pane to reopen it".into(),
            }],
            stopped_windows: vec![StoppedWindow {
                window: 2,
                reason: "Window 2's saved panes could not be read".into(),
                recovery: "The saved file is kept unchanged".into(),
            }],
            labels: Default::default(),
        };
        assert!(preview.preserves_consent(&preview));
        let mut changed = preview.clone();
        changed.stopped[0].pane = TerminalId::new();
        assert!(!preview.preserves_consent(&changed));
        changed = preview.clone();
        changed.stopped[0].reason = "ended before it recorded its conversation".into();
        assert!(!preview.preserves_consent(&changed));
        changed = preview.clone();
        changed.stopped.clear();
        assert!(!preview.preserves_consent(&changed));
        changed = preview.clone();
        changed.stopped_windows[0].window = 1;
        assert!(!preview.preserves_consent(&changed));
        changed = preview.clone();
        changed.stopped_windows[0].reason = "another reason".into();
        assert!(!preview.preserves_consent(&changed));
        changed = preview.clone();
        changed.stopped.push(changed.stopped[0].clone());
        assert!(!preview.preserves_consent(&changed));
        changed = preview.clone();
        changed.stopped[0].label = "Renamed".into();
        assert!(!preview.preserves_consent(&changed));
    }

    /// A source that cannot prepare any update says so in the words the
    /// review shows, rather than asking the person to retry what retrying
    /// never clears.
    #[test]
    fn a_source_that_cannot_prepare_any_update_says_only_a_service_stop_installs() {
        let mut daemon = blocked();
        daemon.blockers = vec![
            UNRESOLVED_CHECKPOINT.into(),
            PRESERVATION_UNAVAILABLE.into(),
            PROVIDER_UNCONFIRMED.into(),
        ];
        let notices = daemon.review_notices();
        assert_eq!(notices.len(), 3, "{notices:?}");
        assert!(
            notices
                .iter()
                .all(|notice| notice.contains("waiting will not")
                    && notice.ends_with(
                        "means stopping the background service and the work running in it."
                    )),
            "{notices:?}"
        );
        assert!(daemon.needs_service_stop_to_install());
        daemon.blockers = vec!["Wait for starting sessions to finish opening.".into()];
        assert!(!daemon.needs_service_stop_to_install());
    }

    /// A waiting conversation, one that needs attention, one the update
    /// carries, and agent launches still settling.
    pub(in crate::update) fn blocked() -> DaemonImpact {
        let mut daemon = waiting();
        daemon.sessions[0].disposition = Disposition::Blocked;
        daemon.sessions[0].reason = STOPPED_WITH_UNSETTLED_WORK.into();
        let mut carried = daemon.sessions[0].clone();
        carried.id = TerminalId::new();
        carried.title = "Shell".into();
        carried.disposition = Disposition::Continues;
        carried.reason = "Keeps running".into();
        daemon.sessions.push(carried);
        daemon
            .blockers
            .push("Additional agent launches must settle before updating".into());
        daemon
    }

    pub(in crate::update) fn blocked_preview() -> Preview {
        Preview {
            editors: Vec::new(),
            candidate: Candidate {
                version: "9.8.7".into(),
                protocol: 32,
                digest: "original".into(),
            },
            replaces_daemon: true,
            daemon: Some(blocked()),
            from_version: String::new(),
            windows: 0,
            stopped: Vec::new(),
            stopped_windows: Vec::new(),
            labels: Default::default(),
        }
    }

    #[test]
    fn a_refusal_names_only_what_holds_the_update_back_in_review_wording() {
        let mut preview = Preview {
            daemon: Some(waiting()),
            ..blocked_preview()
        };
        assert_eq!(preview.refusal(), None, "waiting for idle is not refused");
        preview = blocked_preview();
        let refusal = preview.refusal().unwrap();
        assert_eq!(
            refusal.sessions,
            vec![RefusedSession {
                title: "Claude".into(),
                reason:
                    "Its provider stopped with unfinished work. Close this chat before updating."
                        .into(),
            }]
        );
        assert_eq!(
            refusal.blockers,
            ["Agents are still starting. Wait for them to finish opening before updating."]
        );
        assert_eq!(
            refusal.summary(),
            "1 chat or terminal needs attention and other work must finish first"
        );
        assert_eq!(
            refusal.message(),
            "Update not installed: 1 chat or terminal needs attention and other work must finish first. \
             Details: Claude: Its provider stopped with unfinished work. \
             Close this chat before updating; \
             Agents are still starting. Wait for them to finish opening before updating."
        );

        // The sidebar's name tells untitled conversations apart, as the
        // terminal review does.
        let id = preview.daemon.as_ref().unwrap().sessions[0].id;
        preview.labels.names.insert(id, "Release review".into());
        assert_eq!(
            preview.refusal().unwrap().sessions[0].title,
            "Release review"
        );

        // Free-form source diagnostics never reach the record.
        let daemon = preview.daemon.as_mut().unwrap();
        daemon.sessions[0].reason = "socket /run/private/token refused".into();
        daemon.blockers = vec!["internal: lease 42 busy".into()];
        let refusal = preview.refusal().unwrap();
        assert!(!refusal.message().contains("socket"));
        assert!(!refusal.message().contains("lease 42"));

        let mut service = blocked_preview();
        service.daemon.as_mut().unwrap().sessions.clear();
        assert_eq!(
            service.refusal().unwrap().summary(),
            "other work must finish first"
        );
        let mut sessions = blocked_preview();
        let daemon = sessions.daemon.as_mut().unwrap();
        daemon.blockers.clear();
        daemon.sessions[1].disposition = Disposition::Blocked;
        assert_eq!(
            sessions.refusal().unwrap().summary(),
            "2 chats and terminals need attention"
        );
        let expired = Refusal {
            expired: true,
            ..sessions.refusal().unwrap()
        };
        assert_eq!(
            expired.summary(),
            "the review expired while 2 chats and terminals need attention"
        );
    }

    #[test]
    fn older_preview_json_defaults_the_outcomes_and_context() {
        let preview: Preview = serde_json::from_value(serde_json::json!({
            "candidate": {"version":"2", "protocol":160, "digest":"same"},
            "replaces_daemon":false, "daemon":null
        }))
        .unwrap();
        assert!(preview.stopped.is_empty());
        assert!(preview.stopped_windows.is_empty());
        assert!(preview.labels.names.is_empty());
        assert!(preview.from_version.is_empty());
        assert_eq!(preview.windows, 0);
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Candidate {
    pub version: String,
    pub protocol: u16,
    /// Content hash of the verified release archive or installed matched set.
    pub digest: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Preview {
    #[serde(default)]
    pub editors: Vec<crate::install_guard::EditorCompanion>,
    pub candidate: Candidate,
    /// Compatible updates leave the daemon and its entire inventory in place.
    pub replaces_daemon: bool,
    pub daemon: Option<DaemonImpact>,
    #[serde(default)]
    pub from_version: String,
    #[serde(default)]
    pub windows: usize,
    #[serde(default)]
    pub stopped: Vec<super::source_inspection::StoppedPane>,
    #[serde(default)]
    pub stopped_windows: Vec<super::source_inspection::StoppedWindow>,
    #[serde(flatten)]
    pub labels: super::source_inspection::ReviewInventory,
}

impl Preview {
    /// What holds this preview back, if anything has to be resolved by hand
    /// before it can install. Each session is named as the review names it.
    pub fn refusal(&self) -> Option<Refusal> {
        let daemon = self.daemon.as_ref().filter(|daemon| daemon.blocked())?;
        Some(Refusal {
            sessions: daemon
                .sessions
                .iter()
                .filter(|session| session.disposition == Disposition::Blocked)
                .map(|session| {
                    let review = self.session_review(session);
                    RefusedSession {
                        title: self
                            .labels
                            .names
                            .get(&session.id)
                            .cloned()
                            .unwrap_or(review.title),
                        reason: review.reason,
                    }
                })
                .collect(),
            blockers: daemon.review_notices(),
            expired: false,
        })
    }

    /// `session`'s review, naming the background tasks and commands it stops.
    pub fn session_review(&self, session: &SessionImpact) -> SessionReview {
        let mut review = session.review_naming(self.labels.subagents.get(&session.id));
        if session.disposition != Disposition::Blocked
            && let Some(commands) = self.stopped_commands(session)
        {
            review.reason.push_str(&format!(" {commands}."));
        }
        review
    }

    /// The commands stopping `session`'s provider ends, in words. A blocked
    /// one stops only once the person says so, which names them then.
    /// One whose provider already stopped has none left for the update to end.
    pub fn stopped_commands(&self, session: &SessionImpact) -> Option<String> {
        if session.disposition == Disposition::Continues || session.already_stopped() {
            return None;
        }
        crate::chat::running_commands::will_stop(self.labels.running_commands.get(&session.id)?)
    }

    /// What an idle wait still waits for, each named as the review names
    /// it, in the review's order.
    pub fn waiting_for_idle(&self) -> Vec<Waiting> {
        self.daemon
            .iter()
            .flat_map(|daemon| &daemon.sessions)
            .flat_map(|session| {
                let conversation = session.disposition == Disposition::WaitsForIdle
                    && session.wait_reason() != Some(WaitReason::TerminalInput);
                let terminal = session.settles_terminal_input();
                let name = self.labels.names.get(&session.id).unwrap_or(&session.title);
                [(conversation, false), (terminal, true)]
                    .into_iter()
                    .filter(|(waiting, _)| *waiting)
                    .map(move |(_, terminal)| Waiting {
                        id: session.id,
                        name: name.clone(),
                        terminal,
                    })
            })
            .collect()
    }

    /// What a confirmed update still waits for, at a glance: "2 conversations still
    /// finishing: Fix login, Audit the parser". `None` once nothing is left.
    pub fn finishing_summary(&self) -> Option<String> {
        finishing_summary(&self.waiting_for_idle())
    }

    pub(super) fn with_inspection(
        mut self,
        inspection: &super::source_inspection::SourceInspection,
    ) -> Self {
        self.labels.details = inspection.details.clone();
        self.stopped = inspection.stopped.clone();
        self.stopped_windows = inspection.stopped_windows.clone();
        self.labels.names = inspection.labels.clone();
        self
    }

    /// Stop consent binds the candidate and exact listed owners. Activity is
    /// display-only here; the ordinary review has already settled the wait.
    pub(super) fn preserves_stop_consent(&self, observed: &Self) -> bool {
        self.candidate == observed.candidate
            && self.replaces_daemon == observed.replaces_daemon
            && self.daemon.as_ref().map(|daemon| &daemon.capability.proof)
                == observed
                    .daemon
                    .as_ref()
                    .map(|daemon| &daemon.capability.proof)
    }

    pub fn preserves_consent(&self, observed: &Self) -> bool {
        self.consents(observed, Stage::Review)
    }

    /// See [`DaemonImpact::keeping_waits`].
    pub fn keeping_waits(&self, mut observed: Self) -> Self {
        if let Some(reviewed) = &self.daemon
            && let Some(daemon) = observed.daemon.take()
        {
            observed.daemon = Some(reviewed.keeping_waits(daemon));
        }
        observed
    }

    /// See [`DaemonImpact::waiting_again`].
    pub fn waiting_again(&self, observed: &Self) -> Self {
        let mut waits = self.clone();
        if let (Some(reviewed), Some(current)) = (&self.daemon, &observed.daemon) {
            waits.daemon = Some(reviewed.waiting_again(current));
        }
        waits
    }

    pub(super) fn keeping_input_consent(&self, mut observed: Self, granted: bool) -> Self {
        if let (Some(approved), Some(current)) = (&self.daemon, &mut observed.daemon) {
            approved.keep_input_consent(current, granted);
        }
        observed
    }

    /// See [`DaemonImpact::covers`]. A reviewed owner's new title is covered.
    pub fn covers(&self, observed: &Self) -> bool {
        self.consents(observed, Stage::Confirmed)
    }

    /// What [`Self::covers`] finds no longer covered, including top-level
    /// stopped outcomes, console capabilities, candidate, daemon presence,
    /// and per-session changes.
    pub fn uncovered(&self, observed: &Self) -> Option<String> {
        self.consent_gap(observed, Stage::Confirmed)
    }

    fn consents(&self, observed: &Self, stage: Stage) -> bool {
        self.consent_gap(observed, stage).is_none()
    }

    fn consent_gap(&self, observed: &Self, stage: Stage) -> Option<String> {
        if let Some(gap) = self.stopped_outcome_gap(observed) {
            return Some(gap);
        }
        if let Some(gap) = self.console_capability_gap(observed) {
            return Some(gap);
        }
        if self.candidate != observed.candidate {
            return Some(if self.candidate.version != observed.candidate.version {
                format!(
                    "the target update build changed from {} to {}",
                    self.candidate.version, observed.candidate.version
                )
            } else {
                format!("the target update build {} changed", self.candidate.version)
            });
        }
        if self.replaces_daemon != observed.replaces_daemon {
            return Some("whether the update replaces the background service changed".into());
        }
        match (&self.daemon, &observed.daemon) {
            (None, None) => {}
            (Some(previous), Some(current)) => {
                if let Some(gap) = previous.consent_gap(current, stage) {
                    return Some(gap);
                }
            }
            (None, Some(_)) => {
                return Some("the background service became active since review".into());
            }
            (Some(_), None) => return Some("the background service stopped since review".into()),
        }

        let mut settled = self.clone();
        // Editor census entries describe independent companions; their protocol
        // preflight remains separate from consent to this update's consequences.
        settled.editors.clone_from(&observed.editors);
        // Names only label the tasks the daemon comparison bound by ID, and
        // commands start and end while an update waits.
        settled
            .labels
            .subagents
            .clone_from(&observed.labels.subagents);
        settled
            .labels
            .running_commands
            .clone_from(&observed.labels.running_commands);
        if let (Some(previous), Some(current)) = (&mut settled.daemon, &observed.daemon) {
            for session in &mut previous.sessions {
                let Some(now) = current
                    .sessions
                    .iter()
                    .find(|now| now.id == session.id && now.kind == session.kind)
                else {
                    return Some(format!(
                        "{} is no longer present in the observed sessions",
                        session.title
                    ));
                };
                // The daemon comparison above proved these are the same owners
                // and only permitted activity settlement or shrinking task sets.
                // Keep other source reasons, saved outcomes and notices so
                // settling work cannot conceal any other change to the review.
                // A title is part of a review until it is answered. From then
                // on it only names the same owner, and a chat can get one
                // whenever its turn ends.
                if stage == Stage::Confirmed {
                    session.title.clone_from(&now.title);
                }
                session.disposition = now.disposition;
                session.paired_input_pending = now.paired_input_pending;
                // A wait doesn't approve interruption. For work that will
                // cross the handoff now, the daemon already rejected a wider warning.
                // Nor does the wait for background tasks nothing stops, which
                // stands in place of the interruption the daemon permitted.
                if now.reason.unconfirmed_agent_run()
                    || (session.reason.unconfirmed_agent_run()
                        && now.reason != SessionCause::PendingDelivery)
                    || now.reason == SessionCause::BackgroundUnstoppable
                    || session.reason == SessionCause::BackgroundUnstoppable
                    // Nor does a terminal's wait for its input, which only
                    // delays carrying it.
                    || now.reason == SessionCause::TerminalInputSettling
                    || session.reason == SessionCause::TerminalInputSettling
                    // Nor does a provider that stopped by itself, which
                    // leaves the update less to stop.
                    || now.already_stopped()
                    || session.reason == SessionCause::ProviderEnded
                {
                    session.reason.clone_from(&now.reason);
                }
                session
                    .interrupted_subagents
                    .clone_from(&now.interrupted_subagents);
            }
        }
        if super::review::Review::from(&settled) != super::review::Review::from(observed) {
            if let (Some(previous), Some(current)) = (&settled.daemon, &observed.daemon) {
                for session in &previous.sessions {
                    if let Some(now) = current
                        .sessions
                        .iter()
                        .find(|now| now.id == session.id && now.kind == session.kind)
                        && (session.title != now.title || session.reason != now.reason)
                    {
                        return Some(format!(
                            "{}'s review details changed from \"{}\" to \"{}\"",
                            now.title, session.reason, now.reason
                        ));
                    }
                }
            }
            return Some("the update review details changed".into());
        }
        None
    }

    fn stopped_outcome_gap(&self, observed: &Self) -> Option<String> {
        if super::source_inspection::SourceInspection::same_outcomes(
            &self.stopped,
            &self.stopped_windows,
            &observed.stopped,
            &observed.stopped_windows,
        ) {
            return None;
        }
        let mut previous_panes = BTreeMap::new();
        for pane in &self.stopped {
            if previous_panes
                .insert((pane.pane, pane.kind), pane)
                .is_some()
            {
                return Some(format!(
                    "stopped pane \"{}\" was reported more than once in review",
                    pane.label
                ));
            }
        }
        let mut current_panes = BTreeMap::new();
        for pane in &observed.stopped {
            if current_panes.insert((pane.pane, pane.kind), pane).is_some() {
                return Some(format!(
                    "stopped pane \"{}\" was reported more than once",
                    pane.label
                ));
            }
        }
        for (key, pane) in &current_panes {
            match previous_panes.get(key) {
                None => {
                    return Some(format!(
                        "pane \"{}\" would now be stopped: {}",
                        pane.label, pane.reason
                    ));
                }
                Some(previous) if previous.reason != pane.reason => {
                    return Some(format!(
                        "stopped outcome for pane \"{}\" changed from \"{}\" to \"{}\"",
                        pane.label, previous.reason, pane.reason
                    ));
                }
                Some(_) => {}
            }
        }
        for (key, pane) in &previous_panes {
            if !current_panes.contains_key(key) {
                return Some(format!(
                    "pane \"{}\" is no longer listed as stopped",
                    pane.label
                ));
            }
        }
        let mut previous_windows = BTreeMap::new();
        for window in &self.stopped_windows {
            if previous_windows.insert(window.window, window).is_some() {
                return Some(format!(
                    "stopped window {} was reported more than once in review",
                    window.window
                ));
            }
        }
        let mut current_windows = BTreeMap::new();
        for window in &observed.stopped_windows {
            if current_windows.insert(window.window, window).is_some() {
                return Some(format!(
                    "stopped window {} was reported more than once",
                    window.window
                ));
            }
        }
        for (key, window) in &current_windows {
            match previous_windows.get(key) {
                None => {
                    return Some(format!(
                        "window {} would now be stopped: {}",
                        window.window, window.reason
                    ));
                }
                Some(previous) if previous.reason != window.reason => {
                    return Some(format!(
                        "stopped outcome for window {} changed from \"{}\" to \"{}\"",
                        window.window, previous.reason, window.reason
                    ));
                }
                Some(_) => {}
            }
        }
        for (key, window) in &previous_windows {
            if !current_windows.contains_key(key) {
                return Some(format!(
                    "window {} is no longer listed as stopped",
                    window.window
                ));
            }
        }
        Some("the stopped panes or windows changed".into())
    }

    fn console_capability_gap(&self, observed: &Self) -> Option<String> {
        let previous = &self.labels.details.console_capabilities;
        let current = &observed.labels.details.console_capabilities;
        if previous == current {
            return None;
        }
        let label_for = |id: &TerminalId| {
            observed
                .labels
                .names
                .get(id)
                .or_else(|| self.labels.names.get(id))
                .cloned()
                .unwrap_or_else(|| id.to_string())
        };
        for (id, now) in current {
            match previous.get(id) {
                None => {
                    return Some(format!(
                        "console capability for {} appeared ({:?})",
                        label_for(id),
                        now.capability
                    ));
                }
                Some(prev) if prev != now => {
                    return Some(format!(
                        "console capability for {} changed from {:?} to {:?}",
                        label_for(id),
                        prev.capability,
                        now.capability
                    ));
                }
                Some(_) => {}
            }
        }
        for id in previous.keys() {
            if !current.contains_key(id) {
                return Some(format!(
                    "console capability for {} is no longer present",
                    label_for(id)
                ));
            }
        }
        Some("console capabilities changed".into())
    }
}
