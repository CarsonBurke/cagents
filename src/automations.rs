//! Durable recurring work. Scheduling records refer to the shared execution
//! service's agents and runs; they never imply that a prompt was sent twice.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    account::{AccountId, routing::Hold},
    agent_execution,
    model::{AgentId, ChannelId, RunId},
};

pub mod builtin;
mod cadence;
pub mod difference;
mod duplicate;
pub mod merges;
pub mod new_candidates;
pub mod prompts;
pub mod schedule;
pub mod share;

pub use cadence::cadence;

pub const MAX_NAME_BYTES: usize = 160;
pub const MAX_PRECHECK_BYTES: usize = 16 * 1024;
pub const MAX_HISTORY_PAGE: usize = 100;
pub const MAX_LIFECYCLE_EVENTS: usize = 256;
pub const MAX_CONCURRENT_PRECHECKS: usize = 4;
pub const DEFAULT_PRECHECK_SECONDS: u32 = 30;
pub const MAX_PRECHECK_SECONDS: u32 = 300;
pub const MIN_COMMAND_TRIGGER_INTERVAL_SECONDS: u32 = 10;
pub const DEFAULT_COMMAND_TRIGGER_INTERVAL_SECONDS: u32 = 60;
pub const MAX_COMMAND_TRIGGER_INTERVAL_SECONDS: u32 = 24 * 60 * 60;
pub const MAX_TRIGGER_INPUT_BYTES: usize = 64 * 1024;
pub const MAX_TRIGGER_SOURCE_BYTES: usize = 128;
/// The variable that tells a trigger's command and a precheck when the bot's
/// last run started, as RFC 3339. Unset before its first.
pub const LAST_RUN_ENV: &str = "CAGENTS_BOT_LAST_RUN";
pub const MAX_EXTRA_TRIGGERS: usize = 16;

/// Payload carried when an external caller (such as `cagents bot trigger`)
/// fires a bot with event data.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalTrigger {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

impl ExternalTrigger {
    /// Whether it brings no text, and so only starts a run.
    pub fn is_empty(&self) -> bool {
        [&self.input, &self.source]
            .into_iter()
            .flatten()
            .all(|text| text.trim().is_empty())
    }

    pub fn validate(&self) -> Result<(), String> {
        if let Some(input) = &self.input {
            if input.len() > MAX_TRIGGER_INPUT_BYTES {
                return Err(format!(
                    "Trigger input must fit within {MAX_TRIGGER_INPUT_BYTES} bytes"
                ));
            }
            if input.contains('\0') {
                return Err("Trigger input cannot contain NUL bytes".into());
            }
        }
        if let Some(source) = &self.source
            && (source.len() > MAX_TRIGGER_SOURCE_BYTES || source.chars().any(char::is_control))
        {
            return Err(format!(
                "Trigger source must be a single line up to {MAX_TRIGGER_SOURCE_BYTES} bytes without control characters"
            ));
        }
        Ok(())
    }
}

/// Additional bot presentation, workspace-scoping, and multi-trigger options
/// flattened onto [`Definition`] in JSON.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BotOptions {
    /// Whether this bot is pinned in the sidebar's Bots section.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pinned: bool,
    /// Whether this bot runs in a project-agnostic workspace rather than a
    /// single open project checkout.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub project_agnostic: bool,
    /// Additional triggers attached to this bot beyond its primary `when`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_triggers: Vec<When>,
    /// Which trigger each of [`Definition::all_triggers`] is, in that order.
    /// Empty where they are 1, 2 and so on, and from a writer that says
    /// nothing of them, whose triggers the daemon [tells
    /// apart](Definition::settle_triggers) as it saves.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub trigger_ids: Vec<TriggerId>,
    /// The last ID given to a trigger of this bot, where no trigger has it any
    /// more: another one never gets it.
    #[serde(default, skip_serializing_if = "is_no_trigger")]
    pub last_trigger_id: TriggerId,
    /// With [`CACHE_FALLBACK_MINUTES`] as [`Definition::reuse_minutes`],
    /// whether they stand for [`KeepsChat::UntilCacheExpires`] or are a time
    /// someone chose. A reader from before this keeps the chat for those
    /// minutes. A writer that says nothing, as one from then, leaves it as it
    /// was: the daemon [settles it](Definition::settle_chat) as it saves.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until_cache_expires: Option<bool>,
}

/// Names one trigger of a bot, for as long as it has it: what a trigger keeps,
/// such as when its command is next due, and the runs it started stay its own
/// while it or others are edited. Another bot's may have the same.
pub type TriggerId = u32;

fn is_no_trigger(id: &TriggerId) -> bool {
    *id == 0
}

impl BotOptions {
    /// Whether it has none of these options. Which trigger is which isn't one,
    /// and neither is what its reuse time stands for.
    pub fn is_default(&self) -> bool {
        !self.pinned && !self.project_agnostic && self.extra_triggers.is_empty()
    }
}

/// Deterministic daemon-owned workspace directory for a project-agnostic bot.
pub fn bot_workspace_dir(data_dir: &std::path::Path, id: Uuid) -> std::path::PathBuf {
    data_dir.join("bots").join(id.to_string())
}

/// The bot whose own folder `path` is, as [`bot_workspace_dir`] names it on
/// any device.
pub fn folder_bot(path: &std::path::Path) -> Option<Uuid> {
    let name = path.file_name()?.to_str()?;
    let bot = Uuid::try_parse(name).ok()?;
    (path.parent()?.file_name()? == "bots" && bot.to_string() == name).then_some(bot)
}

/// What a run's diagnostic starts with that lists what ended with its chat.
pub const STOPPED_WITH_IT: &str =
    "What its agent had left running in the background stopped with it: ";
/// What a finished run's diagnostic starts with, before any it has of its own,
/// while its agent may still have more to say.
pub const SUBAGENTS_AT_WORK: &str =
    "Its subagents are still at work, so its agent may have more to say.";
pub const MISFIRE_GRACE_MS: u64 = 15 * 60 * 1000;
/// The longest [`Definition::reuse_minutes`]: thirty days.
pub const MAX_REUSE_MINUTES: u32 = 30 * 24 * 60;
/// How long a bot that keeps its chat [until its cache
/// expires](KeepsChat::UntilCacheExpires) keeps one whose provider says nothing
/// of its cache.
pub const CACHE_FALLBACK_MINUTES: u32 = 30;

/// Which runs of a bot go on in the chat of the last one.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum KeepsChat {
    /// None: each starts a new one.
    Never,
    /// Those that start while the provider still has the chat cached, so that
    /// going on costs less than starting over, and before it is so long that
    /// the provider would compact it.
    #[default]
    UntilCacheExpires,
    /// Those that start within this many minutes of the last one's end.
    Minutes(u32),
    /// All, for as long as it stays open.
    Always,
}

impl KeepsChat {
    /// What a mode and a reuse time say, `until_cache_expires` being whether
    /// [`CACHE_FALLBACK_MINUTES`] stand for that.
    pub fn new(mode: SessionMode, minutes: Option<u32>, until_cache_expires: bool) -> Self {
        match (mode, minutes) {
            (SessionMode::Fresh, _) => Self::Never,
            (SessionMode::Reuse, None) => Self::Always,
            (SessionMode::Reuse, Some(CACHE_FALLBACK_MINUTES)) if until_cache_expires => {
                Self::UntilCacheExpires
            }
            (SessionMode::Reuse, Some(minutes)) => Self::Minutes(minutes),
        }
    }

    /// The mode and the reuse time that say this to a version from before
    /// [`Self::UntilCacheExpires`] too.
    pub fn mode_and_minutes(self) -> (SessionMode, Option<u32>) {
        match self {
            Self::Never => (SessionMode::Fresh, None),
            Self::Always => (SessionMode::Reuse, None),
            Self::UntilCacheExpires => (SessionMode::Reuse, Some(CACHE_FALLBACK_MINUTES)),
            Self::Minutes(minutes) => (SessionMode::Reuse, Some(minutes)),
        }
    }
}

/// Active schedule management requires user authority. Hosted conversations
/// may inspect their own project and prepare immutable requests for approval.
/// Revisions fence stale editors and confirmations.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Request {
    List {
        after: Option<Uuid>,
        limit: usize,
    },
    Show {
        id: Uuid,
    },
    Create {
        /// The ID to create it under, so that sending the request again
        /// returns the automation already made. Its sender chooses it. Only
        /// [`crate::terminal_ipc::named::AutomationJson`] carries it.
        #[serde(skip)]
        id: Option<Uuid>,
        definition: Definition,
    },
    Edit {
        id: Uuid,
        revision: u64,
        definition: Definition,
    },
    SetEnabled {
        id: Uuid,
        revision: u64,
        enabled: bool,
        confirmed: bool,
        /// See [`Request::shown_command`].
        #[serde(skip)]
        shown_command: Option<u64>,
    },
    Remove {
        id: Uuid,
        revision: u64,
    },
    RunNow {
        id: Uuid,
        execution_revision: u64,
        request: Uuid,
        confirmed: bool,
        /// See [`Request::shown_command`].
        #[serde(skip)]
        shown_command: Option<u64>,
        /// Optional external trigger payload (`input` and `source` label).
        /// Carried only by [`crate::terminal_ipc::named::AutomationJson`].
        #[serde(skip)]
        external: Option<ExternalTrigger>,
    },
    Cancel {
        id: Uuid,
        firing: Uuid,
    },
    History {
        /// None includes retained runs from removed definitions.
        id: Option<Uuid>,
        before: Option<HistoryCursor>,
        limit: usize,
    },
    ShowFiring {
        id: Uuid,
    },
    ShowRun {
        run: RunId,
    },
    /// Prepare an immutable request for user approval. This confers no
    /// authority to edit an existing schedule or execute unattended work.
    Propose {
        request: Uuid,
        definition: Definition,
        /// The saved bot to change to `definition`, instead of adding one. The
        /// daemon makes the same request of an agent's [`Self::Edit`] or
        /// [`Self::SetEnabled`] that the agent may not make itself. Carried only
        /// by [`crate::terminal_ipc::named::AutomationJson`], to a daemon with
        /// [`BotChanges`](crate::terminal_ipc::capabilities::Capability::BotChanges),
        /// as another would add a bot.
        #[serde(skip)]
        changes: Option<ChangeOf>,
    },
    Proposal {
        id: Uuid,
    },
    PendingProposals {
        repository: std::path::PathBuf,
        after: Option<Uuid>,
        limit: usize,
    },
    ResolveProposal {
        id: Uuid,
        revision: u64,
        approved: bool,
    },
    /// Read bounded lifecycle receipts, independently of provider outcomes.
    Audit {
        id: Uuid,
        before: Option<u64>,
        limit: usize,
    },
    /// Which automations answer each live session's permission prompts, and
    /// the prompts they left for the person. Sent only as
    /// [`crate::terminal_ipc::named::AutomationJson`], as are those below.
    PromptAnswering,
    /// Turns answering a session's prompts off, or back on, for every
    /// automation and for the sessions that resume it.
    SetSessionPrompts {
        session: crate::model::TerminalId,
        answered: bool,
    },
    /// What automations decided about prompts, newest first; `automation`
    /// and `session` narrow it.
    PromptDecisions {
        automation: Option<Uuid>,
        session: Option<crate::model::TerminalId>,
        limit: usize,
    },
}

impl Request {
    /// For a request that agrees to runs which follow a saved command, the
    /// revision of the command whose instructions the person was shown. They
    /// agreed to those, so the daemon refuses it once the command says
    /// something else.
    ///
    /// Carried only by [`crate::terminal_ipc::named::AutomationJson`]: the
    /// positional layout older peers read has no place for it.
    pub fn shown_command(&self) -> Option<u64> {
        match self {
            Self::SetEnabled { shown_command, .. } | Self::RunNow { shown_command, .. } => {
                *shown_command
            }
            _ => None,
        }
    }

    pub fn shown_command_mut(&mut self) -> Option<&mut Option<u64>> {
        match self {
            Self::SetEnabled { shown_command, .. } | Self::RunNow { shown_command, .. } => {
                Some(shown_command)
            }
            _ => None,
        }
    }

    pub fn external_trigger(&self) -> Option<&ExternalTrigger> {
        match self {
            Self::RunNow { external, .. } => external.as_ref(),
            _ => None,
        }
    }

    pub fn external_trigger_mut(&mut self) -> Option<&mut Option<ExternalTrigger>> {
        match self {
            Self::RunNow { external, .. } => Some(external),
            _ => None,
        }
    }

    /// The saved bot that a proposal is to change.
    pub fn proposed_change(&self) -> Option<&ChangeOf> {
        match self {
            Self::Propose { changes, .. } => changes.as_ref(),
            _ => None,
        }
    }

    /// Whether asking twice does no more than asking once.
    pub fn only_reads(&self) -> bool {
        matches!(
            self,
            Self::List { .. }
                | Self::Show { .. }
                | Self::History { .. }
                | Self::ShowFiring { .. }
                | Self::ShowRun { .. }
                | Self::Proposal { .. }
                | Self::PendingProposals { .. }
                | Self::Audit { .. }
                | Self::PromptAnswering
                | Self::PromptDecisions { .. }
        )
    }
    pub fn definition_mut(&mut self) -> Option<&mut Definition> {
        match self {
            Self::Create { definition, .. }
            | Self::Edit { definition, .. }
            | Self::Propose { definition, .. } => Some(definition),
            _ => None,
        }
    }

    /// Whether the daemon takes this from an agent, which it then holds to what
    /// the agent itself may do.
    pub fn allowed_from_hosted_conversation(&self) -> bool {
        matches!(
            self,
            Self::List { .. }
                | Self::Show { .. }
                | Self::History { .. }
                | Self::Audit { .. }
                | Self::ShowFiring { .. }
                | Self::ShowRun { .. }
                | Self::Propose { .. }
                | Self::Edit { .. }
                | Self::SetEnabled { .. }
                | Self::Proposal { .. }
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Response {
    Listed(Vec<Summary>),
    Automation(Box<Automation>),
    Firing(Box<Firing>),
    History(HistoryPage),
    Detail(Box<RunDetail>),
    Removed,
    CancellationRequested,
    Proposal(Box<Proposal>),
    Proposals(Vec<ProposalSummary>),
    Audit(LifecyclePage),
    PromptAnswering(prompts::Status),
    PromptDecisions(
        #[serde(serialize_with = "prompts::serialize_decisions")] Vec<prompts::Decision>,
    ),
}

/// Actor classes describe the admitted operation, never a guessed person.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LifecycleActor {
    UserManagement,
    System,
}

impl LifecycleActor {
    pub fn label(self) -> &'static str {
        match self {
            Self::UserManagement => "User management",
            Self::System => "System",
        }
    }
}

/// Fixed causes exclude prompt bodies, launch environment and provider diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LifecycleCause {
    Created,
    Edited,
    Enabled,
    Disabled,
    Removed,
    ProjectClosed,
    StartPaused,
    PrecheckInterrupted,
    PrecheckRecovered,
    PrecheckPaused,
    ProjectUnavailable,
    ReleaseBlocked,
    RunInterrupted,
    ReleaseRecovered,
    Moved,
}

/// What kept a run from starting, when that paused its automation. Saved with
/// the run, whose [`Firing::diagnostic`] has the particulars.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StartProblem {
    /// Its folder can't be used, as when it was moved or deleted. Versions
    /// before [`Self::FolderUnconfirmed`] and [`Self::FolderDifferent`] record
    /// those as this too.
    Folder,
    /// Nothing says that another folder is at its path, but what was saved
    /// can't show that it is the same one: a restart may number disks anew.
    FolderUnconfirmed,
    /// Another folder is at its path.
    FolderDifferent,
    Account,
    Permission,
    Schedule,
    Request,
    /// The saved command it runs was removed, or asks for something the
    /// automation has no value for.
    Command,
    /// One a newer version records.
    #[serde(other)]
    Other,
}

/// What versions before [`StartProblem::FolderUnconfirmed`] said of a folder
/// they couldn't take for the one saved, without telling the two doubts apart.
const TARGET_REPLACED: &str =
    "Automation target was replaced; review and save its target again before running";

/// The refusal to turn an automation on without the person's confirmation. It
/// comes after its folder was looked at, so it also says that the folder is
/// the one the automation was saved with.
pub const CONFIRM_ENABLING: &str = "Confirm unattended execution before enabling this automation";

/// The refusal to read or change an automation that isn't there.
pub const NOT_FOUND: &str = "Automation was removed or does not exist";

/// The refusal to create an automation again under an ID whose automation has
/// another definition.
pub const SAVED_OTHERWISE: &str =
    "This automation is already saved, with other settings. Edit it to change them.";

/// The refusal to create an automation again under an ID whose automation has
/// been removed. The app then saves what was written under another.
pub const REMOVED_SINCE: &str =
    "This automation was saved, and has been removed since. Save again to add it as a new one.";

impl StartProblem {
    /// The doubts about a folder that the person settles by confirming it.
    const FOLDER_DOUBTS: [Self; 2] = [Self::FolderUnconfirmed, Self::FolderDifferent];

    /// The doubt about its folder that a daemon's `refusal` tells, which
    /// clients put words of their own around.
    pub fn folder_doubt(refusal: &str) -> Option<Self> {
        Self::FOLDER_DOUBTS
            .into_iter()
            .find(|doubt| refusal.contains(doubt.why_paused()))
            .or_else(|| Self::was_folder_doubt(refusal).then_some(Self::FolderUnconfirmed))
    }

    /// Whether `refusal` is an earlier version's, which names its own remedy.
    pub fn was_folder_doubt(refusal: &str) -> bool {
        refusal.contains(TARGET_REPLACED)
    }

    /// Whether `why`, as [`LifecycleCause::why_paused`] gives it, is about the
    /// automation's folder.
    pub fn blames_folder(why: &str) -> bool {
        why == Self::Folder.why_paused() || Self::folder_doubt(why).is_some()
    }

    /// Why it paused the automation, or refuses to start it, and what to do.
    /// Windows, also of other versions, know [`Self::Folder`] by these words.
    pub fn why_paused(self) -> &'static str {
        match self {
            Self::Folder => {
                "cagents couldn't use its folder: it may have been moved, deleted or replaced. Check it under Edit and save it again, then enable the automation."
            }
            Self::FolderUnconfirmed => {
                "cagents can't tell whether its folder is still the same one, which can happen after a restart. If it's the right folder, confirm it to let the automation run."
            }
            Self::FolderDifferent => {
                "A different folder is now where its folder was. If it's the right folder, confirm it to let the automation run."
            }
            Self::Account => {
                "cagents couldn't use its account. Check the account under Edit, then turn the automation on again."
            }
            Self::Permission => {
                "Its agent doesn't have the chosen permission mode. Choose another under Edit, then turn the automation on again."
            }
            Self::Schedule => {
                "cagents couldn't work out when it runs next. Check its schedule under Edit, then turn the automation on again."
            }
            Self::Request => {
                "cagents couldn't send its instructions. Its last run says why. Change them under Edit, then turn the automation on again."
            }
            Self::Command => {
                "Its saved command was removed, or now needs something this automation doesn't give it. Its last run says which. Change the command under Edit, then turn the automation on again."
            }
            Self::Other => {
                "Its last run couldn't start. Open that run to see why, then turn the automation on again."
            }
        }
    }
}

/// Said in place of [`LifecycleCause::why_paused`] once what blocked the
/// automation is over.
pub const NOTHING_HOLDS_IT: &str =
    "Nothing holds this automation up any more. Turn it on to carry on.";

/// Said of a run skipped because the one before it was asking the person
/// something.
pub const WAITED_FOR_ANSWER: &str = "The run before it was waiting for your answer.";

/// The receipt with which the system paused the automation last, of `events`
/// newest first; `None` when its owner paused it, or enabled it again since.
/// One its owner had already turned off, or never enabled, is the system's only
/// while it is blocked, which keeps it from being enabled.
pub fn system_pause(events: impl IntoIterator<Item = LifecycleEvent>) -> Option<LifecycleEvent> {
    let mut off = events
        .into_iter()
        .take_while(|event| !event.enabled)
        .peekable();
    let blocked = off.peek().is_some_and(|newest| newest.blocked);
    let pause = off
        .find(|event| {
            event.cause.why_paused(None).is_some()
                || matches!(
                    event.cause,
                    LifecycleCause::Created | LifecycleCause::Disabled
                )
        })
        .filter(|event| event.cause.why_paused(None).is_some())?;
    if blocked {
        return Some(pause);
    }
    // The oldest receipt since it last ran is what turned it off.
    let turned_off = off.last().map_or(pause.cause, |event| event.cause);
    let by_owner = matches!(
        turned_off,
        LifecycleCause::Created | LifecycleCause::Disabled | LifecycleCause::Edited
    );
    (!by_owner).then_some(pause)
}

impl LifecycleCause {
    pub fn actor(self) -> LifecycleActor {
        match self {
            Self::Created | Self::Edited | Self::Enabled | Self::Disabled | Self::Removed => {
                LifecycleActor::UserManagement
            }
            Self::ProjectClosed
            | Self::StartPaused
            | Self::PrecheckInterrupted
            | Self::PrecheckRecovered
            | Self::PrecheckPaused
            | Self::ProjectUnavailable
            | Self::ReleaseBlocked
            | Self::RunInterrupted
            | Self::ReleaseRecovered
            | Self::Moved => LifecycleActor::System,
        }
    }

    /// Why this receipt paused the automation without its owner, and what to do
    /// about it; `None` for a receipt that doesn't pause it. `stopped_by` is
    /// what kept the run of a [`Self::StartPaused`] from starting. Fixed text,
    /// so the page, the list, a notification and the CLI can all show it.
    /// Windows, also of other versions, know [`Self::PrecheckInterrupted`] and
    /// [`Self::ReleaseBlocked`] by these words.
    pub fn why_paused(self, stopped_by: Option<StartProblem>) -> Option<&'static str> {
        Some(match self {
            Self::ProjectClosed | Self::ProjectUnavailable => {
                "It was paused because its project was closed. Turn it on again once the project is open."
            }
            Self::StartPaused => stopped_by.unwrap_or(StartProblem::Other).why_paused(),
            Self::PrecheckInterrupted => {
                "cagents can't tell whether its first command has ended. Restart the computer it runs on, then enable the automation again."
            }
            Self::PrecheckPaused => {
                "The computer it runs on restarted before the result of its first command was saved. Check what the command did, then turn the automation on again."
            }
            Self::RunInterrupted => {
                "Its last run was cut off. Check what its chat got done, end that chat, then turn the automation on again."
            }
            Self::ReleaseBlocked => {
                "Its last run is over, but its chat is still open. End that chat, then enable the automation again."
            }
            Self::Created
            | Self::Edited
            | Self::Enabled
            | Self::Disabled
            | Self::Removed
            | Self::PrecheckRecovered
            | Self::ReleaseRecovered
            | Self::Moved => return None,
        })
    }

    /// Whether what it pauses over also blocks the automation, until the run
    /// it names is let go of.
    pub fn blocks(self) -> bool {
        matches!(
            self,
            Self::PrecheckInterrupted | Self::RunInterrupted | Self::ReleaseBlocked
        )
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Created => "Created",
            Self::Edited => "Edited",
            Self::Enabled => "Turned on",
            Self::Disabled => "Turned off",
            Self::Removed => "Removed",
            Self::ProjectClosed => "Project closed",
            Self::StartPaused => "Paused before launch",
            Self::PrecheckInterrupted => "Precheck interrupted",
            Self::PrecheckRecovered => "Precheck cleanup recovered",
            Self::PrecheckPaused => "Paused after precheck",
            Self::ProjectUnavailable => "Paused because project is unavailable",
            Self::ReleaseBlocked => "Session cleanup blocked",
            Self::RunInterrupted => "Run interrupted",
            Self::ReleaseRecovered => "Session cleanup recovered",
            Self::Moved => "Moved to another project",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LifecycleEvent {
    pub sequence: u64,
    pub automation: Uuid,
    pub revision: u64,
    pub occurred_ms: u64,
    pub cause: LifecycleCause,
    pub actor: LifecycleActor,
    pub enabled: bool,
    pub blocked: bool,
    pub firing: Option<Uuid>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LifecyclePage {
    pub events: Vec<LifecycleEvent>,
    /// Continue before this monotonic receipt sequence, independent of wall time.
    pub next: Option<u64>,
    /// Earlier events were never recorded or have left the bounded retention.
    /// Their actor and cause cannot be reconstructed from current state.
    pub earlier_events_unavailable: bool,
}

/// A saved execution configuration, separate from active scheduler records.
/// Its request ID is immutable: changed settings require another proposal,
/// never reuse the approval of the previous configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(remote = "Self")]
pub struct Proposal {
    pub id: Uuid,
    pub revision: u64,
    pub owner: agent_execution::Origin,
    pub requested: Definition,
    pub definition: Definition,
    pub target_identity: DirectoryIdentity,
    pub channel_title: Option<String>,
    pub created_ms: u64,
    #[serde(with = "proposal_state_wire")]
    pub state: ProposalState,
    /// The saved bot it would change. None asks for a new one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changes: Option<Box<ProposedChange>>,
}

impl Proposal {
    /// The project it is listed under: that of the bot as it is now, or of the
    /// one to be added. For a bot of no project, the folder it has to itself.
    pub fn repository(&self) -> &std::path::Path {
        let bot = match &self.changes {
            Some(change) => &change.saved,
            None => &self.definition,
        };
        let target = &bot.agent.target;
        if bot.is_project_agnostic() {
            &target.directory
        } else {
            &target.repository
        }
    }
}

/// What an agent asks to have done to a saved bot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangeOf {
    pub automation: Uuid,
    /// The bot's revision that the agent read.
    pub revision: u64,
    /// Whether to turn it on as well.
    #[serde(default)]
    pub turns_on: bool,
}

/// What a [`Proposal`] to change a saved bot starts from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProposedChange {
    pub automation: Uuid,
    /// The bot's revision that it would change, and no other.
    pub revision: u64,
    /// What the bot was at that revision.
    pub saved: Definition,
    /// It is also to be turned on.
    pub turns_on: bool,
    /// It is to be turned off, and nothing else about it changes.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub turns_off: bool,
    /// Why the agent couldn't do it itself, as a sentence without its stop.
    /// Empty where it only asked.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub because: String,
}

/// What agents changed about a saved bot since the person last changed it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentChange {
    /// The conversation that did last.
    pub by: agent_execution::Lineage,
    /// What it was called.
    pub name: String,
    pub at_ms: u64,
    /// Whether other conversations changed it before that one.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub with_others: bool,
    /// Whether the person approved a change since the first of them, which
    /// undoing takes back too.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub with_approved: bool,
    /// What the bot was before the first of them did.
    pub saved: Box<Definition>,
    /// Whether an agent turned the bot off.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub turned_off: bool,
}

impl AgentChange {
    /// What the agent did to the bot, which is `now`.
    pub fn did(&self, now: &Definition) -> &'static str {
        match (*self.saved != *now, self.turned_off) {
            (true, true) => "Changed and turned off",
            (_, true) => "Turned off",
            _ => "Changed",
        }
    }

    /// Follows the name of the conversation, where it wasn't the only one.
    pub fn others(&self) -> &'static str {
        if self.with_others { " and others" } else { "" }
    }
}

pub use crate::proposals::ProposalState;

mod proposal_state_wire {
    use super::ProposalState;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use uuid::Uuid;

    #[derive(Serialize, Deserialize)]
    enum Wire {
        Pending,
        Approved {
            automation: Uuid,
            execution_revision: u64,
        },
        Declined,
    }

    pub(super) fn serialize<S: Serializer>(
        value: &ProposalState,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        let wire = match *value {
            ProposalState::Pending => Wire::Pending,
            ProposalState::Approved { target, revision } => Wire::Approved {
                automation: target,
                execution_revision: revision,
            },
            ProposalState::Declined => Wire::Declined,
        };
        wire.serialize(serializer)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<ProposalState, D::Error> {
        Ok(match Wire::deserialize(deserializer)? {
            Wire::Pending => ProposalState::Pending,
            Wire::Approved {
                automation,
                execution_revision,
            } => ProposalState::Approved {
                target: automation,
                revision: execution_revision,
            },
            Wire::Declined => ProposalState::Declined,
        })
    }
}

/// Pending lists do not load or transfer every saved prompt and precheck.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(remote = "Self")]
pub struct ProposalSummary {
    pub id: Uuid,
    pub revision: u64,
    pub repository: std::path::PathBuf,
    /// What the bot is called, which for a saved one is its name as it is now:
    /// the one that an agent would give it could be another bot's.
    pub name: String,
    /// The bot that it would change, if it isn't to be a new one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changes: Option<Uuid>,
}

impl From<&Proposal> for ProposalSummary {
    fn from(proposal: &Proposal) -> Self {
        Self {
            id: proposal.id,
            revision: proposal.revision,
            repository: proposal.repository().to_path_buf(),
            name: match &proposal.changes {
                Some(change) => &change.saved,
                None => &proposal.definition,
            }
            .name
            .clone(),
            changes: proposal.changes.as_ref().map(|change| change.automation),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(remote = "Self")]
pub struct RunDetail {
    pub definition: Definition,
    pub firing: Firing,
    pub agent: Option<agent_execution::Agent>,
    pub run: Option<agent_execution::Run>,
    /// The chat belongs to the workspace after interactive takeover.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub chat_detached: bool,
    /// The prompt its agent was sent, once it was: the automation's
    /// instructions with whatever the run was about filled in. Absent from
    /// a daemon that doesn't say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionMode {
    #[default]
    Fresh,
    Reuse,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SchedulePattern {
    Hourly {
        minute: u8,
    },
    Daily {
        hour: u8,
        minute: u8,
    },
    Weekdays {
        hour: u8,
        minute: u8,
    },
    /// Monday is 1 and Sunday is 7, matching the editor's weekday order.
    Weekly {
        weekday: u8,
        hour: u8,
        minute: u8,
    },
    Cron {
        expression: String,
    },
}

/// A reuse time as the editor and an automation's page say it.
pub fn reuse_time_label(minutes: Option<u32>) -> String {
    const DAY: u32 = 24 * 60;
    let plural =
        |count: u32, unit: &str| format!("{count} {unit}{}", if count == 1 { "" } else { "s" });
    match minutes {
        None => "Never".into(),
        Some(minutes) if minutes % (7 * DAY) == 0 => plural(minutes / (7 * DAY), "week"),
        Some(minutes) if minutes % DAY == 0 => plural(minutes / DAY, "day"),
        Some(minutes) if minutes % 60 == 0 => plural(minutes / 60, "hour"),
        Some(minutes) => plural(minutes, "minute"),
    }
}

/// The days [`SchedulePattern::Weekly`] counts from 1.
pub const WEEKDAYS: [&str; 7] = [
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
    "Sunday",
];

impl SchedulePattern {
    /// The schedule as a person reads it, in its own timezone: `Weekdays at
    /// 08:30`, and a cron expression in words where it has them. The
    /// expression itself is the editor's.
    pub fn phrase(&self) -> String {
        match self {
            Self::Hourly { minute } => format!("Every hour at :{minute:02}"),
            Self::Daily { hour, minute } => format!("Every day at {hour:02}:{minute:02}"),
            Self::Weekdays { hour, minute } => format!("Weekdays at {hour:02}:{minute:02}"),
            Self::Weekly {
                weekday,
                hour,
                minute,
            } => match WEEKDAYS.get(usize::from(*weekday).wrapping_sub(1)) {
                Some(day) => format!("Every {day} at {hour:02}:{minute:02}"),
                None => "Invalid schedule".into(),
            },
            Self::Cron { .. } => self.expression().map_or_else(
                |_| "Invalid schedule".into(),
                |cron| cadence(&cron).unwrap_or_else(|| format!("Cron {cron}")),
            ),
        }
    }

    pub fn expression(&self) -> Result<String, String> {
        let (hour, minute) = match self {
            Self::Hourly { minute } => (0, *minute),
            Self::Daily { hour, minute }
            | Self::Weekdays { hour, minute }
            | Self::Weekly { hour, minute, .. } => (*hour, *minute),
            Self::Cron { expression } => {
                if expression.len() > 256
                    || expression.split_whitespace().count() != 5
                    || expression.chars().any(|c| c.is_control())
                {
                    return Err("A cron schedule must contain five fields (minute, hour, day, month, weekday)".into());
                }
                return Ok(expression.split_whitespace().collect::<Vec<_>>().join(" "));
            }
        };
        if hour > 23 || minute > 59 {
            return Err("Schedule time must use hours 0–23 and minutes 0–59".into());
        }
        Ok(match self {
            Self::Hourly { .. } => format!("{minute} * * * *"),
            Self::Daily { .. } => format!("{minute} {hour} * * *"),
            Self::Weekdays { .. } => format!("{minute} {hour} * * 1-5"),
            Self::Weekly { weekday, .. } => {
                if !(1..=7).contains(weekday) {
                    return Err(
                        "Weekly schedules require a weekday from Monday (1) through Sunday (7)"
                            .into(),
                    );
                }
                format!("{minute} {hour} * * {}", weekday % 7)
            }
            Self::Cron { .. } => unreachable!(),
        })
    }
}

/// What starts an automation's runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum When {
    Schedule(Schedule),
    /// An agent stopping on a permission prompt or question. Each run is
    /// shown the prompts waiting, after the automation's own prompt, and
    /// answers them as the person would; see [`prompts`].
    PermissionPrompt {
        scope: PromptScope,
    },
    /// The pull request of a branch checked out in one of the project's
    /// worktrees merging. Each run is told which pull request and worktree,
    /// after the automation's own prompt; see [`merges`]. A merge starts each
    /// such automation once, and only one turned on before it merged.
    PullRequestMerged {
        scope: PromptScope,
    },
    /// The steward queue having items. Each run works on one, in its worktree,
    /// and the automation's prompt is all it is told, with the placeholders
    /// for the item filled in; see [`crate::candidates::steward`].
    StewardQueue {
        scope: PromptScope,
        /// How many of its runs may be under way at once.
        #[serde(default = "one")]
        at_once: u32,
    },
    /// Triggered externally via CLI (`cagents bot trigger`), script/webhook,
    /// or direct conversation in chat.
    External {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
    },
    /// Runs an arbitrary shell command on an interval in the bot's workspace;
    /// exit status 0 wakes the bot and passes stdout as the trigger payload.
    ShellCommand {
        command: String,
        #[serde(default = "default_command_trigger_interval")]
        interval_seconds: u32,
        #[serde(default = "default_precheck_seconds")]
        timeout_seconds: u32,
    },
    /// Branches and pull requests that are new among the candidates. A run is
    /// told of those no run of this trigger was told of before; see
    /// [`new_candidates`].
    NewCandidates {
        scope: PromptScope,
        /// When it looks for them; `None` as they appear.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        schedule: Option<Schedule>,
    },
}

fn one() -> u32 {
    1
}

fn default_command_trigger_interval() -> u32 {
    DEFAULT_COMMAND_TRIGGER_INTERVAL_SECONDS
}

fn default_precheck_seconds() -> u32 {
    DEFAULT_PRECHECK_SECONDS
}

impl When {
    pub fn schedule(&self) -> Option<&Schedule> {
        match self {
            Self::Schedule(schedule) => Some(schedule),
            Self::PermissionPrompt { .. }
            | Self::PullRequestMerged { .. }
            | Self::StewardQueue { .. }
            | Self::External { .. }
            | Self::ShellCommand { .. }
            | Self::NewCandidates { .. } => None,
        }
    }

    pub fn schedule_mut(&mut self) -> Option<&mut Schedule> {
        match self {
            Self::Schedule(schedule) => Some(schedule),
            Self::PermissionPrompt { .. }
            | Self::PullRequestMerged { .. }
            | Self::StewardQueue { .. }
            | Self::External { .. }
            | Self::ShellCommand { .. }
            | Self::NewCandidates { .. } => None,
        }
    }

    /// Where the event that starts it may happen, when an event does.
    pub fn scope(&self) -> Option<PromptScope> {
        match self {
            Self::Schedule(_) | Self::External { .. } | Self::ShellCommand { .. } => None,
            Self::PermissionPrompt { scope }
            | Self::PullRequestMerged { scope }
            | Self::StewardQueue { scope, .. }
            | Self::NewCandidates { scope, .. } => Some(*scope),
        }
    }

    /// Whether it answers agents' permission prompts.
    pub fn answers_prompts(&self) -> bool {
        matches!(self, Self::PermissionPrompt { .. })
    }

    /// Whether it answers those of every project, as only a bot that answers
    /// other devices' does.
    pub fn answers_every_project(&self) -> bool {
        *self
            == Self::PermissionPrompt {
                scope: PromptScope::Everywhere,
            }
    }

    /// Whether it goes on after a run of it lost its provider, whose agent is
    /// then closed, rather than waiting for the person to look into that.
    pub fn outlives_interruption(&self) -> bool {
        self.answers_prompts() || self.stewards()
    }

    /// Whether it works through the steward queue.
    pub fn stewards(&self) -> bool {
        matches!(self, Self::StewardQueue { .. })
    }

    /// Whether external CLI/push calls trigger this bot.
    pub fn is_external(&self) -> bool {
        matches!(self, Self::External { .. })
    }

    /// Whether a shell command trigger wakes this bot.
    pub fn is_shell_command(&self) -> bool {
        matches!(self, Self::ShellCommand { .. })
    }

    /// Whether new candidates start it.
    pub fn is_new_candidates(&self) -> bool {
        matches!(self, Self::NewCandidates { .. })
    }

    /// How many of its runs may be under way at once.
    pub fn at_once(&self) -> usize {
        match self {
            Self::StewardQueue { at_once, .. } => (*at_once).max(1) as usize,
            _ => 1,
        }
    }

    /// Whether an event starts it, rather than a schedule. One an event
    /// starts has no next occurrence.
    pub fn is_event(&self) -> bool {
        !matches!(self, Self::Schedule(_))
    }

    /// Redacted copy for `Summary` list rows (which omit shell commands and
    /// prompts).
    pub fn list_redacted(&self) -> Self {
        match self {
            Self::ShellCommand {
                interval_seconds,
                timeout_seconds,
                ..
            } => Self::ShellCommand {
                command: String::new(),
                interval_seconds: *interval_seconds,
                timeout_seconds: *timeout_seconds,
            },
            other => other.clone(),
        }
    }

    /// Concise human description of this trigger, suitable for bot lists and
    /// inspector rows.
    pub fn trigger_summary(&self) -> String {
        match self {
            Self::Schedule(schedule) => schedule.pattern.phrase(),
            Self::PermissionPrompt {
                scope: PromptScope::Everywhere,
            } => "Agent permission prompt".into(),
            Self::PermissionPrompt {
                scope: PromptScope::Project,
            } => "Permission prompt in project".into(),
            Self::PullRequestMerged {
                scope: PromptScope::Everywhere,
            } => "Pull request merged".into(),
            Self::PullRequestMerged {
                scope: PromptScope::Project,
            } => "PR merged in project".into(),
            Self::StewardQueue {
                scope: PromptScope::Everywhere,
                ..
            } => "Steward queue".into(),
            Self::StewardQueue {
                scope: PromptScope::Project,
                ..
            } => "Steward queue in project".into(),
            Self::NewCandidates { scope, schedule } => {
                let what = match scope {
                    PromptScope::Everywhere => "New candidates",
                    PromptScope::Project => "New candidates in project",
                };
                schedule.as_ref().map_or_else(
                    || what.into(),
                    |schedule| format!("{what} · {}", schedule.pattern.phrase()),
                )
            }
            Self::External { label: Some(label) } if !label.trim().is_empty() => {
                crate::hidden_text::shown_line(label.trim()).into_owned()
            }
            Self::External { .. } => "CLI / external trigger".into(),
            Self::ShellCommand {
                command,
                interval_seconds,
                ..
            } => {
                let every = if *interval_seconds > 0 && *interval_seconds % 3600 == 0 {
                    format!("{}h", interval_seconds / 3600)
                } else if *interval_seconds > 0 && *interval_seconds % 60 == 0 {
                    format!("{}m", interval_seconds / 60)
                } else {
                    format!("{interval_seconds}s")
                };
                let mut lines = command.trim().lines();
                let preview = lines.next().unwrap_or("");
                let has_more_lines = lines.next().is_some();
                let cut: String = preview.chars().take(36).collect();
                let more = if has_more_lines || cut.len() < preview.len() {
                    "…"
                } else {
                    ""
                };
                let cut = crate::hidden_text::reveal_command(&cut).unwrap_or(cut);
                if preview.is_empty() {
                    format!("Shell command · every {every}")
                } else {
                    format!("Every {every} · {cut}{more}")
                }
            }
        }
    }

    /// An external trigger with its label said to be one, for where a person
    /// agrees to it: the label is free text, which could read as another kind
    /// of trigger. `None` for one without a label, and for any other trigger.
    pub fn labeled_external(&self) -> Option<String> {
        match self {
            Self::External { label: Some(label) } if !label.trim().is_empty() => Some(format!(
                "`cagents bot trigger`, labeled “{}”",
                crate::hidden_text::shown_line(label.trim())
            )),
            _ => None,
        }
    }

    /// What starts an automation an event starts, as a list or editor
    /// says it; `None` for a schedule, which describes itself.
    pub fn event_summary(&self) -> Option<&'static str> {
        match self {
            Self::Schedule(_) => None,
            Self::PermissionPrompt {
                scope: PromptScope::Everywhere,
            } => Some("When an agent asks for permission"),
            Self::PermissionPrompt {
                scope: PromptScope::Project,
            } => Some("When an agent in this project asks for permission"),
            Self::PullRequestMerged {
                scope: PromptScope::Everywhere,
            } => Some("When a pull request merges"),
            Self::PullRequestMerged {
                scope: PromptScope::Project,
            } => Some("When a pull request of a worktree in this project merges"),
            Self::StewardQueue {
                scope: PromptScope::Everywhere,
                ..
            } => Some("When the steward queue has items"),
            Self::StewardQueue {
                scope: PromptScope::Project,
                ..
            } => Some("When the steward queue has items of this project"),
            Self::External { .. } => Some("When triggered externally or via CLI"),
            Self::ShellCommand { .. } => Some("When a command trigger succeeds"),
            Self::NewCandidates {
                scope: PromptScope::Everywhere,
                ..
            } => Some("When there are new candidates"),
            Self::NewCandidates {
                scope: PromptScope::Project,
                ..
            } => Some("When there are new candidates in this project"),
        }
    }
}

/// Where the event that starts an automation may happen. A prompt goes to
/// one [`When::PermissionPrompt`] automation: one for its own project before
/// one for every project, then the oldest. A merge starts every
/// [`When::PullRequestMerged`] automation that covers its project. An item of
/// the steward queue goes to one [`When::StewardQueue`] automation, chosen as
/// for a prompt. New candidates start every [`When::NewCandidates`] automation
/// that covers their project.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PromptScope {
    /// The automation's own project.
    Project,
    /// Any open project.
    #[default]
    Everywhere,
}

impl PromptScope {
    pub fn label(self) -> &'static str {
        match self {
            Self::Project => "In this project",
            Self::Everywhere => "In every project",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Schedule {
    pub pattern: SchedulePattern,
    /// An explicit IANA name; never inherited from the daemon's environment.
    pub timezone: String,
}

impl Schedule {
    fn validate(&self) -> Result<(), String> {
        self.pattern.expression()?;
        if self.timezone.is_empty()
            || self.timezone.len() > 128
            || self
                .timezone
                .chars()
                .any(|character| character.is_whitespace() || character.is_control())
        {
            return Err("Choose an explicit IANA timezone, such as America/Vancouver".into());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Precheck {
    /// Runs once via /bin/sh in the explicit target directory. This is an
    /// authorized command, not a read-only predicate that may be retried.
    pub command: String,
    pub timeout_seconds: u32,
}

/// What a person wrote in the form of an automation and has not saved, as
/// their window saves it. The daemon never sees it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnsentAutomation {
    /// The automation it changes and the revision that was read; none for a
    /// new one.
    pub base: Option<(Uuid, u64)>,
    /// The saved definition the edit began from, which tells an edit made
    /// elsewhere since from a revision that only turned it on or off. None
    /// for a new one, where its path can't be saved, in a record from before
    /// this was kept, and where another version wrote one this can't read:
    /// what the person wrote is still theirs.
    #[serde(
        default,
        deserialize_with = "readable_definition",
        skip_serializing_if = "Option::is_none"
    )]
    pub saved: Option<Box<Definition>>,
    /// Whether the person was told that saving it replaces an edit made
    /// elsewhere.
    #[serde(default)]
    pub replaces: bool,
    /// The built-in it began as.
    pub builtin: Option<builtin::Reference>,
    pub name: String,
    pub prompt: String,
    /// The saved command its runs follow instead, and the answer typed to
    /// what that asks for.
    #[serde(default)]
    pub command: Option<CommandChoice>,
    pub agent: crate::commands::UnsentAgent,
    /// The account chosen or saved; none under Auto.
    pub account: Option<crate::account::AccountId>,
    pub account_chosen: bool,
    /// Where it runs, unless its path can't be saved.
    pub target: Option<crate::agent_execution::Target>,
    /// Every trigger as the form had it. Versions up to 0.2.25 read what
    /// follows instead, which holds as much of them as it can, and leave this
    /// out of what they write. None too where another version wrote one this
    /// can't read.
    #[serde(
        default,
        deserialize_with = "readable_triggers",
        skip_serializing_if = "Option::is_none"
    )]
    pub triggers: Option<Vec<UnsentTrigger>>,
    /// What starts it first, and how often, as the form names them, so that a
    /// version with other choices takes none for another.
    pub trigger: String,
    pub schedule: String,
    pub scope: PromptScope,
    pub at_once: u32,
    pub timezone: String,
    pub time: String,
    pub minute: String,
    pub cron: String,
    pub weekday: usize,
    /// For versions up to 0.2.21, which read it; see [`Visibility`].
    #[serde(default)]
    pub visibility: Visibility,
    pub reuse: bool,
    pub reuse_minutes: Option<u32>,
    /// As [`BotOptions::until_cache_expires`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until_cache_expires: Option<bool>,
    /// Whether a command decides if it runs, which, and for how long at most.
    pub precheck: bool,
    pub shell: String,
    pub timeout: String,
    #[serde(default)]
    pub pinned: bool,
    #[serde(default)]
    pub project_agnostic: bool,
    #[serde(default)]
    pub extra_triggers: Vec<When>,
    #[serde(default)]
    pub trigger_ids: Vec<TriggerId>,
    #[serde(default)]
    pub last_trigger_id: TriggerId,
    #[serde(default)]
    pub trigger_label: String,
    #[serde(default)]
    pub trigger_command: String,
    #[serde(default)]
    pub trigger_interval: String,
    #[serde(default)]
    pub trigger_timeout: String,
    /// The linked devices chosen in it, if that isn't what was saved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub devices: Option<UnsentDevices>,
}

/// One trigger as it was typed in the form, which may be nothing that can be
/// saved yet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnsentTrigger {
    pub id: TriggerId,
    /// What it is, and how often it comes, as [`UnsentAutomation`] names them.
    pub trigger: String,
    pub schedule: String,
    pub scope: PromptScope,
    pub at_once: u32,
    pub timezone: String,
    pub time: String,
    pub minute: String,
    pub cron: String,
    pub weekday: usize,
    pub label: String,
    pub command: String,
    pub interval: String,
    pub timeout: String,
}

fn readable_triggers<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Vec<UnsentTrigger>>, D::Error> {
    let triggers = serde_json::Value::deserialize(deserializer)?;
    Ok(serde_json::from_value(triggers).unwrap_or_default())
}

/// The linked devices whose prompts a bot is to answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnsentDevices {
    /// Also each one linked later.
    pub every: bool,
    pub devices: Vec<String>,
    /// Those of them ticked by hand.
    pub by_hand: Vec<String>,
}

fn readable_definition<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Box<Definition>>, D::Error> {
    let saved = serde_json::Value::deserialize(deserializer)?;
    Ok(serde_json::from_value(saved).unwrap_or_default())
}

/// Whether the automation's agent appears at its destination. Every run does:
/// versions up to 0.2.21 could keep one out of the window, and read this.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Visibility {
    Headless,
    #[default]
    Headfull,
}

/// A saved command an automation runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandChoice {
    pub id: Uuid,
    /// What it was called at the last save, for when it is gone. The daemon
    /// fills it in.
    #[serde(default)]
    pub name: String,
    /// The command's revision whose instructions the definition holds. The
    /// daemon fills it in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<u64>,
    /// What it asks for, when it asks for anything.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<String>,
    /// The question [`Self::input`] answers, as the command put it. Once the
    /// command asks something else, that is no answer to it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub question: Option<String>,
}

impl CommandChoice {
    /// Whether both run the same command on the same input, however it is
    /// called now.
    pub fn same_run_as(&self, other: &Self) -> bool {
        self.id == other.id && self.input == other.input && self.question == other.question
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(remote = "Self")]
pub struct Definition {
    pub name: String,
    pub prompt: String,
    pub agent: agent_execution::Spec,
    /// Saved as its own key beside the others: `schedule`, as every
    /// definition before events had, or the event's, such as
    /// `permission_prompt`. A scheduled definition keeps that one shape in
    /// storage, files, `--json` and every capability that carries it.
    #[serde(flatten)]
    pub when: When,
    pub session_mode: SessionMode,
    /// With [`SessionMode::Reuse`], how many minutes after its last run
    /// finished the automation's agent may still take the next run. Once
    /// that has passed, the agent is closed and the next run starts a new
    /// conversation. `None` reuses it for as long as it stays open.
    ///
    /// Carried only as JSON: the positional layout older peers read has no
    /// place for it, and a peer from before it drops it when saving.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reuse_minutes: Option<u32>,
    /// Someone chose [`agent.account`](agent_execution::Spec::account) for
    /// its runs, which then stay on it. One saved before this was kept may
    /// name an account only because every definition did, so without it the
    /// runs hold to that account as they did then; see [`Self::hold`]. A
    /// writer needn't say it: the daemon [settles it](Self::settle_account)
    /// as it saves.
    ///
    /// Carried only as JSON, as [`Self::reuse_minutes`] is.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub account_chosen: bool,
    /// The saved command whose instructions its runs follow, as the command
    /// is when each starts. Only its instructions: the agent, its account and
    /// what it may do stay the ones agreed to here, whatever the command
    /// says. [`Self::prompt`] then holds them as they were at the last save.
    ///
    /// Carried only as JSON, as [`Self::reuse_minutes`] is: a peer from before
    /// it, or cagents gone back a release, runs what `prompt` has.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<CommandChoice>,
    pub precheck: Option<Precheck>,
    /// Kept as it was saved for versions that read it; see [`Visibility`].
    /// `None` on a write from a client that says nothing of it.
    #[serde(
        default = "visibility_wire::saved_default",
        skip_serializing_if = "Option::is_none"
    )]
    pub visibility: Option<Visibility>,
    /// The built-in default this automation is, and which revision of its
    /// definition it started from; see [`builtin`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub builtin: Option<builtin::Reference>,
    /// Bot presentation, project-agnostic scoping, and extra triggers.
    /// Flattened into JSON so existing default definitions stay byte-identical.
    #[serde(flatten, default)]
    pub bot: BotOptions,
}

impl Definition {
    /// Every trigger attached to this bot: its primary trigger followed by any
    /// additional triggers.
    pub fn all_triggers(&self) -> impl Iterator<Item = &When> + Clone {
        std::iter::once(&self.when).chain(self.bot.extra_triggers.iter())
    }

    /// Every trigger and its ID, in the order of [`Self::all_triggers`].
    pub fn triggers(&self) -> impl Iterator<Item = (TriggerId, &When)> {
        self.trigger_ids().into_iter().zip(self.all_triggers())
    }

    pub fn trigger(&self, id: TriggerId) -> Option<&When> {
        self.triggers()
            .find_map(|(its, when)| (its == id).then_some(when))
    }

    /// The IDs its writer gave each trigger, unless they can't be right, as
    /// when a release that doesn't know them changed the triggers.
    fn given_trigger_ids(&self) -> Option<&[TriggerId]> {
        let ids = &self.bot.trigger_ids;
        let distinct: std::collections::BTreeSet<_> = ids.iter().filter(|id| **id != 0).collect();
        (ids.len() == 1 + self.bot.extra_triggers.len() && distinct.len() == ids.len())
            .then_some(ids)
    }

    fn trigger_ids(&self) -> Vec<TriggerId> {
        self.given_trigger_ids().map_or_else(
            || (1..).take(1 + self.bot.extra_triggers.len()).collect(),
            <[_]>::to_vec,
        )
    }

    /// The highest ID a trigger of this bot has or had.
    pub fn last_trigger_id(&self) -> TriggerId {
        let highest = self.trigger_ids().into_iter().max().unwrap_or_default();
        highest.max(self.bot.last_trigger_id)
    }

    /// Adds a trigger to the others and returns its ID.
    pub fn add_trigger(&mut self, when: When) -> Result<TriggerId, String> {
        self.require_new_trigger(&when, None)?;
        let id = self
            .last_trigger_id()
            .checked_add(1)
            .ok_or("This bot can't have another trigger")?;
        self.bot.trigger_ids = self.trigger_ids();
        self.bot.trigger_ids.push(id);
        self.bot.extra_triggers.push(when);
        Ok(id)
    }

    /// [`Self::add_trigger`] at the place `at` among them.
    pub fn insert_trigger(&mut self, at: usize, when: When) -> Result<TriggerId, String> {
        let id = self.add_trigger(when)?;
        let extras = &mut self.bot.extra_triggers;
        if at < extras.len() {
            self.bot.trigger_ids[at..].rotate_right(1);
            extras[at.saturating_sub(1)..].rotate_right(1);
            if at == 0 {
                std::mem::swap(&mut self.when, &mut extras[0]);
            }
        }
        Ok(id)
    }

    /// Has the trigger `id` be `when` from now on. The others stay as they are.
    pub fn edit_trigger(&mut self, id: TriggerId, when: When) -> Result<(), String> {
        let at = self.trigger_place(id)?;
        self.require_new_trigger(&when, Some(id))?;
        self.bot.trigger_ids = self.trigger_ids();
        match at.checked_sub(1) {
            None => self.when = when,
            Some(extra) => self.bot.extra_triggers[extra] = when,
        }
        Ok(())
    }

    /// Takes the trigger `id` away. The others stay as they are.
    pub fn remove_trigger(&mut self, id: TriggerId) -> Result<(), String> {
        let at = self.trigger_place(id)?;
        if self.bot.extra_triggers.is_empty() {
            return Err(
                "A bot needs a trigger. Edit this one, or give the bot another before you remove it; to stop the bot, turn it off"
                    .into(),
            );
        }
        self.bot.last_trigger_id = self.last_trigger_id();
        self.bot.trigger_ids = self.trigger_ids();
        self.bot.trigger_ids.remove(at);
        match at.checked_sub(1) {
            None => self.when = self.bot.extra_triggers.remove(0),
            Some(extra) => drop(self.bot.extra_triggers.remove(extra)),
        }
        Ok(())
    }

    fn trigger_place(&self, id: TriggerId) -> Result<usize, String> {
        self.trigger_ids()
            .iter()
            .position(|its| *its == id)
            .ok_or_else(|| format!("This bot has no trigger {id}"))
    }

    /// Refuses a trigger just like another it has, apart from `id`.
    fn require_new_trigger(&self, when: &When, id: Option<TriggerId>) -> Result<(), String> {
        match self
            .triggers()
            .find(|(its, other)| Some(*its) != id && *other == when)
        {
            Some((same, _)) => Err(format!("Trigger {same} of this bot is the same already")),
            None => Ok(()),
        }
    }

    /// Settles which trigger is which, as this is saved in place of `saved`:
    /// one that is unchanged stays the one it was, whatever else changed. One
    /// that changed is the one its writer says, or else, from a writer that
    /// says nothing of IDs, the one that was in its place or the next of its
    /// kind. Any other is new, under an ID no trigger of the bot had.
    pub fn settle_triggers(&mut self, saved: Option<&Self>) {
        let whens: Vec<&When> = self.all_triggers().collect();
        let mut ids: Vec<Option<TriggerId>> = vec![None; whens.len()];
        let mut last = 0;
        if let Some(saved) = saved {
            last = saved.last_trigger_id();
            let before: Vec<(TriggerId, &When)> = saved.triggers().collect();
            let given = self.given_trigger_ids();
            let mut settle = |is_it: &dyn Fn(usize, usize) -> bool| {
                for at in 0..ids.len() {
                    if ids[at].is_none() {
                        let found = (0..before.len())
                            .find(|was| !ids.contains(&Some(before[*was].0)) && is_it(at, *was));
                        ids[at] = found.map(|was| before[was].0);
                    }
                }
            };
            let named = |at: usize, was: usize| given.is_some_and(|ids| ids[at] == before[was].0);
            let same = |at: usize, was: usize| whens[at] == before[was].1;
            settle(&|at, was| named(at, was) && same(at, was));
            settle(&same);
            if given.is_some() {
                settle(&named);
            } else {
                settle(&|at, was| at == was && whens.len() == before.len());
                settle(&|at, was| {
                    std::mem::discriminant(whens[at]) == std::mem::discriminant(before[was].1)
                });
            }
        }
        let ids: Vec<TriggerId> = ids
            .into_iter()
            .map(|id| {
                id.unwrap_or_else(|| {
                    last += 1;
                    last
                })
            })
            .collect();
        let gone = ids.iter().max().is_none_or(|highest| *highest < last);
        self.bot.last_trigger_id = if gone { last } else { 0 };
        self.bot.trigger_ids = if ids.iter().copied().eq((1..).take(ids.len())) {
            Vec::new()
        } else {
            ids
        };
    }

    /// Whether it has triggers together that a peer from before any could be
    /// combined holds impossible. One would take some of them for lost and save
    /// the bot without them.
    pub fn combines_triggers(&self) -> bool {
        let extras = &self.bot.extra_triggers;
        !extras.is_empty() && self.when.outlives_interruption()
            || extras.iter().any(|when| when.scope().is_some())
    }

    /// Whether nothing but events that may happen in any project start it, so
    /// that it belongs to no single project.
    pub fn answers_everywhere(&self) -> bool {
        self.all_triggers()
            .all(|when| when.scope() == Some(PromptScope::Everywhere))
    }

    /// Whether running it by hand has it answer the prompts that wait, which it
    /// does only while it is on, rather than giving it a run of its own.
    pub fn answers_when_run(&self) -> bool {
        self.has_permission_prompt() && !self.starts_without_app_event()
    }

    /// Whether nothing but permission prompts start it.
    pub fn only_answers_prompts(&self) -> bool {
        self.all_triggers().all(When::answers_prompts)
    }

    /// Whether it differs from `saved` in what starts it, and otherwise at most
    /// in how it looks.
    pub fn only_starts_unlike(&self, saved: &Self) -> bool {
        let mut starts = saved.clone();
        starts.when = self.when.clone();
        starts.bot.extra_triggers = self.bot.extra_triggers.clone();
        self.same_execution_as(&starts) && !self.same_execution_as(saved)
    }

    pub fn has_schedule(&self) -> bool {
        self.all_triggers().any(|when| when.schedule().is_some())
    }

    pub fn has_permission_prompt(&self) -> bool {
        self.all_triggers().any(When::answers_prompts)
    }

    pub fn has_pull_request_merged(&self) -> bool {
        self.all_triggers()
            .any(|when| matches!(when, When::PullRequestMerged { .. }))
    }

    pub fn has_steward(&self) -> bool {
        self.all_triggers().any(When::stewards)
    }

    pub fn has_new_candidates(&self) -> bool {
        self.all_triggers().any(When::is_new_candidates)
    }

    pub fn has_external(&self) -> bool {
        self.all_triggers().any(When::is_external)
    }

    pub fn has_shell_command(&self) -> bool {
        self.all_triggers().any(When::is_shell_command)
    }

    /// Whether a manual "Run now" (without an event payload) is supported for
    /// this bot: schedules, external triggers, shell-command bots, and
    /// permission-prompt answerers all support manual runs.
    pub fn can_run_manually(&self) -> bool {
        self.starts_without_app_event() || self.answers_when_run()
    }

    /// Whether something other than an app event starts this bot, so that a
    /// person or `cagents bot trigger` may too.
    pub fn starts_without_app_event(&self) -> bool {
        self.has_external() || self.has_schedule() || self.has_shell_command()
    }

    /// Whether this bot takes what `external` brings. Text from outside goes
    /// only to a bot that a person gave an external trigger.
    pub fn accepts_external_trigger(&self, external: &ExternalTrigger) -> bool {
        self.has_external() || external.is_empty()
    }

    /// Whether this bot runs in a project-agnostic workspace.
    pub fn is_project_agnostic(&self) -> bool {
        self.bot.project_agnostic
    }

    /// Which of its runs go on in the last one's chat.
    pub fn keeps_chat(&self) -> KeepsChat {
        KeepsChat::new(
            self.session_mode,
            self.reuse_minutes,
            self.bot
                .until_cache_expires
                .unwrap_or_else(|| builtin::keeps_chat_until_cache_expires(self.builtin.as_ref())),
        )
    }

    pub fn keep_chat(&mut self, keeps: KeepsChat) {
        (self.session_mode, self.reuse_minutes) = keeps.mode_and_minutes();
        // Only those minutes need telling which of the two they are.
        self.bot.until_cache_expires = (self.reuse_minutes == Some(CACHE_FALLBACK_MINUTES))
            .then_some(keeps == KeepsChat::UntilCacheExpires);
    }

    /// Settles, as this is saved in place of `saved`, what its reuse time
    /// stands for. A writer that says nothing of it changed it only if it
    /// changed the time, and not where that came with another version of a
    /// built-in.
    pub fn settle_chat(&mut self, saved: Option<&Self>) {
        let Some(minutes) = self.reuse_minutes else {
            self.bot.until_cache_expires = None;
            return;
        };
        if minutes != CACHE_FALLBACK_MINUTES {
            self.bot.until_cache_expires = None;
        } else if let Some(saved) = saved {
            if self.bot.until_cache_expires.is_none() {
                self.bot.until_cache_expires = if self.session_mode == saved.session_mode
                    && self.reuse_minutes == saved.reuse_minutes
                {
                    saved.bot.until_cache_expires
                } else if self.builtin == saved.builtin {
                    Some(false)
                } else {
                    None
                };
            } else if self.keeps_chat() == saved.keeps_chat() {
                self.bot.until_cache_expires = saved.bot.until_cache_expires;
            }
        }
    }

    /// Which chat each run goes to, as whoever approves it reads.
    pub fn each_run(&self) -> String {
        match self.keeps_chat() {
            KeepsChat::Never => "Starts a new chat".into(),
            KeepsChat::Always => "Continues the same chat".into(),
            KeepsChat::UntilCacheExpires => {
                "Continues the same chat, starting a new one once its cache expires".into()
            }
            KeepsChat::Minutes(minutes) => format!(
                "Continues the same chat, starting a new one after {} idle",
                reuse_time_label(Some(minutes))
            ),
        }
    }

    /// Whether it differs from `saved` in presentation settings alone. Saving
    /// it unchanged isn't that: it confirms the folder as it is now.
    pub fn only_looks_unlike(&self, saved: &Self) -> bool {
        self.same_execution_as(saved) && !self.saved_as(saved)
    }

    /// Name, visibility, reuse time and pinned are presentation settings: none
    /// changes what a run may do, so changing one keeps the person's
    /// consent and the automation's schedule.
    pub fn same_execution_as(&self, other: &Self) -> bool {
        self.same_instructions_as(other)
            && self.same_launch_as(other)
            && self.when == other.when
            && self.bot.project_agnostic == other.bot.project_agnostic
            && self.bot.extra_triggers == other.bot.extra_triggers
            && self.precheck == other.precheck
    }

    /// Names what its runs do and may do, for telling whether that changed since
    /// a person agreed to it: not what it is called, how it looks, or which model
    /// it asks, and not whether its account was chosen by hand. Nor does it name
    /// the linked devices it answers, which only a person can choose. The
    /// instructions of a saved command are those that [`Self::prompt`] holds,
    /// so this is to be of an automation as it is shown.
    fn what_it_does(&self, folder: &DirectoryIdentity) -> String {
        let agent = &self.agent;
        let command = self
            .command
            .as_ref()
            .map(|command| (command.id, &command.input, &command.question));
        let does = serde_json::json!([
            self.prompt,
            command,
            // Reusing a chat gives later runs access to earlier messages.
            self.session_mode,
            agent.provider,
            agent.account,
            agent.permission_mode,
            agent.target.repository,
            agent.target.directory,
            // The project's own folder instead of a worktree, say.
            agent.target.placement,
            folder,
            self.bot.project_agnostic,
            self.when,
            self.bot.extra_triggers,
            self.precheck,
        ]);
        crate::digest::sha256_hex(does.to_string())
    }

    /// Whether saving it in place of `saved` pauses the automation until the
    /// person agrees to it again. `folder_replaced` is whether another folder
    /// is now where `saved` runs: saving it unchanged then confirms that one.
    pub fn needs_consent_again(&self, saved: &Self, folder_replaced: bool) -> bool {
        !self.same_execution_as(saved) || (folder_replaced && self.saved_as(saved))
    }

    /// Whether `saved` is what the daemon kept of this one: it fills in what
    /// a saved command is called and says, a daemon-assigned project-agnostic
    /// bot workspace, which trigger is which, what its reuse time stands for,
    /// and a visibility left out.
    pub fn saved_as(&self, saved: &Self) -> bool {
        let mut kept = self.clone();
        kept.visibility = kept.visibility.or(saved.visibility);
        kept.bot.trigger_ids = saved.bot.trigger_ids.clone();
        kept.bot.last_trigger_id = saved.bot.last_trigger_id;
        kept.settle_chat(Some(saved));
        if self.bot.project_agnostic
            && saved.bot.project_agnostic
            && self.agent.target.directory.as_os_str().is_empty()
            && self.agent.target.repository.as_os_str().is_empty()
            && self.agent.target.placement.is_none()
            && saved.agent.target.placement.is_none()
        {
            kept.agent.target = saved.agent.target.clone();
        }
        if let (Some(command), Some(other)) = (&self.command, &saved.command) {
            if !command.same_run_as(other) {
                return false;
            }
            kept.command = saved.command.clone();
            kept.prompt = saved.prompt.clone();
        }
        kept == *saved
    }

    /// A saved command's instructions are followed as they are when a run
    /// starts, so a copy of them taken at another time is no change.
    fn same_instructions_as(&self, other: &Self) -> bool {
        match (&self.command, &other.command) {
            (Some(command), Some(others)) => command.same_run_as(others),
            (None, None) => self.prompt == other.prompt,
            _ => false,
        }
    }

    /// Whether an agent started for `other` could take this one's runs.
    pub fn same_launch_as(&self, other: &Self) -> bool {
        self.agent == other.agent
            && self.account_chosen == other.account_chosen
            && self.session_mode == other.session_mode
    }

    /// Settles, as this is saved in place of `saved`, whether its account was
    /// chosen for it. Naming one is a choice, but for the one `saved` names:
    /// an edit of something else sends that along.
    pub fn settle_account(&mut self, saved: Option<&Self>) {
        self.account_chosen = match (&self.agent.account, saved) {
            (None, _) => false,
            (account, Some(saved)) if *account == saved.agent.account => {
                self.account_chosen || saved.account_chosen
            }
            _ => true,
        };
    }

    /// How firmly its runs hold to their account. `None` for one saved before
    /// that was kept: only the reader's default can be told from an account
    /// someone chose, as [`Registry::hold`](crate::account::registry::Registry::hold)
    /// does.
    pub fn hold(&self) -> Option<Hold> {
        match self.agent.account {
            None => Some(Hold::Preferred),
            Some(_) => self.account_chosen.then_some(Hold::Pinned),
        }
    }

    /// Refuses a saved definition that can no longer start, saying how to
    /// recover: one saved before each provider's permission modes were
    /// checked may name another provider's mode.
    pub fn startable(&self) -> Result<(), String> {
        self.agent.check_permission_mode().map_err(|error| {
            format!("{error}. Edit the automation's permission mode to run it again.")
        })
    }

    /// Cheap structural checks shared by clients. The daemon separately checks
    /// cron/timezone semantics, account authority and canonical target identity.
    pub fn validate(&self) -> Result<(), String> {
        if self.name.len() > MAX_NAME_BYTES
            || self.name.chars().any(char::is_control)
            || crate::names::normalize_card_name(&self.name).is_none()
        {
            return Err(format!(
                "Use an automation name with visible text, up to {MAX_NAME_BYTES} bytes, without control characters"
            ));
        }
        if let Some(minutes) = self.reuse_minutes {
            if self.session_mode != SessionMode::Reuse {
                return Err(
                    "A reuse time applies only to an automation that reuses its agent".into(),
                );
            }
            if !(1..=MAX_REUSE_MINUTES).contains(&minutes) {
                return Err(format!(
                    "Reuse time must be between 1 and {MAX_REUSE_MINUTES} minutes (30 days)"
                ));
            }
        }
        let mut spec = self.agent.clone();
        if self.bot.project_agnostic && spec.target.directory.as_os_str().is_empty() {
            spec.target.directory = std::path::PathBuf::from("/bot");
            spec.target.repository = std::path::PathBuf::from("/bot");
        }
        agent_execution::Submit {
            name: None,
            destination: agent_execution::Destination::New(spec),
            prompt: match &self.command {
                // The daemon fills in the command's own.
                Some(_) if self.prompt.is_empty() => self.name.clone(),
                _ => self.prompt.clone(),
            },
            idempotency_key: "validate-automation".into(),
        }
        .validate()?;
        if let Some(command) = &self.command {
            if !(self.has_schedule() || self.has_pull_request_merged() || self.has_new_candidates())
                || self.has_permission_prompt()
                || self.has_steward()
            {
                return Err(
                    "Only an automation that runs on a schedule, when a pull request merges or for new candidates, and doesn't answer permission prompts or work through the steward queue, can run a saved command"
                        .into(),
                );
            }
            if let Some(input) = &command.input
                && (input.trim().is_empty()
                    || input.len() > crate::commands::MAX_INPUT_BYTES
                    || input.contains('\0'))
            {
                return Err(format!(
                    "What the command asks for must contain text and fit within {} bytes",
                    crate::commands::MAX_INPUT_BYTES
                ));
            }
        }
        if self.bot.extra_triggers.len() > MAX_EXTRA_TRIGGERS {
            return Err(format!(
                "A bot can have at most {MAX_EXTRA_TRIGGERS} additional triggers"
            ));
        }
        for trigger in self.all_triggers() {
            if self.bot.project_agnostic
                && matches!(
                    trigger,
                    When::PermissionPrompt {
                        scope: PromptScope::Project
                    } | When::PullRequestMerged {
                        scope: PromptScope::Project
                    } | When::StewardQueue {
                        scope: PromptScope::Project,
                        ..
                    } | When::NewCandidates {
                        scope: PromptScope::Project,
                        ..
                    }
                )
            {
                return Err(
                    "Project-agnostic bots cannot be scoped to a single project; choose Everywhere."
                        .into(),
                );
            }
            match trigger {
                When::Schedule(schedule)
                | When::NewCandidates {
                    schedule: Some(schedule),
                    ..
                } => schedule.validate()?,
                When::NewCandidates { schedule: None, .. } => {}
                When::PermissionPrompt { .. } => {
                    if self.precheck.is_some() {
                        return Err(
                            "An automation that answers permission prompts runs without a precheck"
                                .into(),
                        );
                    }
                }
                When::PullRequestMerged { .. } => {}
                When::StewardQueue { at_once, .. } => {
                    if self.session_mode == SessionMode::Reuse {
                        return Err(
                            "An automation that works through the steward queue starts a new agent for each item"
                                .into(),
                        );
                    }
                    if self.precheck.is_some() {
                        return Err(
                            "An automation that works through the steward queue runs without a precheck"
                                .into(),
                        );
                    }
                    let most = crate::candidates::steward::MAX_AT_ONCE;
                    if !(1..=most).contains(at_once) {
                        return Err(format!(
                            "Between 1 and {most} steward queue items can be worked on at once"
                        ));
                    }
                }
                When::External { label } => {
                    if let Some(label) = label
                        && (label.len() > MAX_NAME_BYTES || label.chars().any(char::is_control))
                    {
                        return Err(format!(
                            "Use a trigger label up to {MAX_NAME_BYTES} bytes without control characters"
                        ));
                    }
                }
                When::ShellCommand {
                    command,
                    interval_seconds,
                    timeout_seconds,
                } => {
                    if command.trim().is_empty()
                        || command.len() > MAX_PRECHECK_BYTES
                        || command.contains('\0')
                    {
                        return Err(format!(
                            "A command trigger must contain 1–{MAX_PRECHECK_BYTES} bytes without NUL characters"
                        ));
                    }
                    if !(MIN_COMMAND_TRIGGER_INTERVAL_SECONDS
                        ..=MAX_COMMAND_TRIGGER_INTERVAL_SECONDS)
                        .contains(interval_seconds)
                    {
                        return Err(format!(
                            "Command trigger interval must be between {MIN_COMMAND_TRIGGER_INTERVAL_SECONDS} and {MAX_COMMAND_TRIGGER_INTERVAL_SECONDS} seconds"
                        ));
                    }
                    if !(1..=MAX_PRECHECK_SECONDS).contains(timeout_seconds) {
                        return Err(format!(
                            "Command trigger timeout must be between 1 and {MAX_PRECHECK_SECONDS} seconds"
                        ));
                    }
                }
            }
        }
        if let Some(precheck) = &self.precheck {
            if precheck.command.trim().is_empty()
                || precheck.command.len() > MAX_PRECHECK_BYTES
                || precheck.command.contains('\0')
            {
                return Err(format!(
                    "A precheck must contain 1–{MAX_PRECHECK_BYTES} bytes without NUL characters"
                ));
            }
            if !(1..=MAX_PRECHECK_SECONDS).contains(&precheck.timeout_seconds) {
                return Err(format!(
                    "Precheck timeout must be between 1 and {MAX_PRECHECK_SECONDS} seconds"
                ));
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Occurrence {
    pub due_ms: u64,
    /// Civil minute without a UTC offset. A repeated DST minute therefore has
    /// one key even though it can correspond to two physical instants.
    pub local: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirectoryIdentity {
    pub device: u64,
    pub inode: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(remote = "Self")]
pub struct Automation {
    pub id: Uuid,
    /// Optimistic edit version, including presentation-only renames.
    pub revision: u64,
    /// The schedule/execution version named by immutable firing claims.
    pub execution_revision: u64,
    pub definition: Definition,
    /// Filesystem authority pinned by the daemon when saving the definition.
    pub target_identity: DirectoryIdentity,
    pub enabled: bool,
    pub created_ms: u64,
    pub updated_ms: u64,
    pub next: Option<Occurrence>,
    pub active_firing: Option<Uuid>,
    pub reuse_agent: Option<AgentId>,
    pub channel: Option<ChannelId>,
    pub blocked: Option<String>,
    /// The runs under way beside [`Self::active_firing`], oldest first, of an
    /// automation that may have several at once. None without that one.
    /// Carried as [`Self::requested_by`] is.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub also_active: Vec<Uuid>,
    /// Why the system paused it, and what to do about it. Read from its
    /// receipts for each reply rather than saved, and carried as
    /// [`Self::requested_by`] is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paused_because: Option<String>,
    /// What to know of its trigger commands. Known to the running daemon
    /// alone, and carried as [`Self::paused_because`] is.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub trigger_notes: Vec<TriggerNote>,
    /// The conversation whose proposal the person approved to create this
    /// automation; `None` for one the person made, or saved before it was
    /// recorded. Saved records carry it; the positional IPC layout does not,
    /// so older peers read the same bytes as before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_by: Option<agent_execution::Lineage>,
    /// What an agent changed, until the person changes the bot. Carried as
    /// [`Self::requested_by`] is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changed_by: Option<AgentChange>,
}

/// Why a trigger command starts nothing, where its bot being on doesn't say.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TriggerNote {
    /// Its place among [`Definition::all_triggers`], as a reply is made.
    pub index: usize,
    /// The sentence that a person reads under it.
    pub said: String,
    /// Names what its command found, while no run has it, for
    /// [`crate::terminal_ipc::named::AutomationDiscardFound`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub holds: Option<String>,
}

impl Automation {
    /// What the person agreed to run, including which folder was at its path.
    /// Saving the same instructions there after replacing that folder changes
    /// what the daemon would let them run against.
    pub fn what_it_does(&self) -> String {
        self.definition.what_it_does(&self.target_identity)
    }

    /// The runs it holds, which are under way or not let go of yet.
    pub fn held(&self) -> impl Iterator<Item = Uuid> + '_ {
        self.active_firing
            .into_iter()
            .chain(self.also_active.iter().copied())
    }

    pub fn holds(&self, firing: Uuid) -> bool {
        self.held().any(|held| held == firing)
    }

    pub fn hold(&mut self, firing: Uuid) {
        if self.active_firing.is_none() {
            self.active_firing = Some(firing);
        } else if !self.holds(firing) {
            self.also_active.push(firing);
        }
    }

    pub fn release(&mut self, firing: Uuid) {
        self.also_active.retain(|held| *held != firing);
        if self.active_firing == Some(firing) {
            self.active_firing = (!self.also_active.is_empty()).then(|| self.also_active.remove(0));
        }
    }
}

/// How an automation relates to the conversation a
/// [`crate::terminal_ipc::named::ChatAutomations`] read names. The strongest
/// relation is reported when several hold, and rows are ordered by it.
///
/// The reply is positional postcard: a new variant here, or in
/// [`FiringState`], reaches an older reader as an undecodable reply, so it
/// needs an `automation.chat_related.v2` capability.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Relation {
    /// The conversation proposed it and the person approved.
    Requested,
    /// Its runs take place in this conversation: it reuses the
    /// conversation's agent, or the conversation is one of its runs.
    RunsHere,
    /// Its runs start in this conversation's channel.
    Channel,
}

/// An automation as a conversation's activity lists it: enough to say when
/// it runs next, whether it can, how it last went, and to pause or resume it
/// at [`RelatedAutomation::revision`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelatedAutomation {
    pub id: Uuid,
    pub revision: u64,
    pub name: String,
    pub enabled: bool,
    pub next: Option<Occurrence>,
    pub active_firing: Option<Uuid>,
    pub last_state: Option<FiringState>,
    /// Why it cannot run until the person acts, if so.
    pub blocked: Option<String>,
    pub relation: Relation,
}

impl RelatedAutomation {
    pub fn new(summary: Summary, relation: Relation) -> Self {
        Self {
            id: summary.id,
            revision: summary.revision,
            name: summary.name,
            enabled: summary.enabled,
            next: summary.next,
            active_firing: summary.active_firing,
            last_state: summary.last_state,
            blocked: summary.blocked,
            relation,
        }
    }
}

/// The most automations a [`crate::terminal_ipc::named::ChatAutomations`]
/// read returns.
pub const MAX_RELATED: usize = MAX_HISTORY_PAGE;

/// The automations related to a conversation, at most [`MAX_RELATED`]:
/// those it requested first, then those that run in it, then those of its
/// channel, each soonest to run first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelatedAutomations {
    pub automations: Vec<RelatedAutomation>,
    /// More are related than [`MAX_RELATED`]; the last in this order are
    /// left out.
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(remote = "Self", rename_all = "snake_case")]
pub enum Trigger {
    Scheduled {
        occurrence: Occurrence,
    },
    /// Caller supplies a stable key so a CLI transport retry returns the same
    /// manual firing rather than creating another provider charge.
    Manual {
        request: Uuid,
    },
    /// Agents stopped on `prompts` permission prompts or questions, which
    /// the firing decides. The firing's input describes them.
    PermissionPrompts {
        request: Uuid,
        prompts: u32,
    },
    /// Pull request `number` of the GitHub repository `repository`
    /// (`owner/name`, or `host/owner/name` off github.com) merged. The
    /// firing's input describes it and the worktree it was checked out in.
    PullRequestMerged {
        request: Uuid,
        repository: String,
        number: u64,
    },
    /// A candidate was queued for stewarding, which is retired: nothing starts
    /// a run this way and the registry restates any that did. It holds its
    /// position, so the triggers after it keep their tags.
    #[serde(rename = "candidate_steward")]
    RetiredCandidateSteward {
        attempt: Uuid,
        candidate: crate::candidates::CandidateId,
        mode: crate::candidates::StewardMode,
    },
    /// An item of the steward queue. The firing's input says all about it.
    StewardQueue {
        /// This try at the item; one queued again gets another.
        attempt: Uuid,
        /// Its branch, or the name of its worktree's folder.
        work: String,
        /// The address of its pull request.
        pull_request: Option<String>,
        mode: crate::candidates::steward::Mode,
    },
}

impl Trigger {
    /// Whether the run answers agents' permission prompts.
    pub fn answers_prompts(&self) -> bool {
        matches!(self, Self::PermissionPrompts { .. })
    }

    /// Whether the run is about an item of the steward queue.
    pub fn stewards(&self) -> bool {
        matches!(self, Self::StewardQueue { .. })
    }

    /// Whether the bot goes on after the run lost its provider, whose agent is
    /// then closed, rather than waiting for the person to look into that.
    pub fn outlives_interruption(&self) -> bool {
        self.answers_prompts() || self.stewards()
    }

    /// Whether `when` is of the kind that starts runs this way. One started by
    /// hand is of no kind.
    pub fn is_of(&self, when: &When) -> bool {
        match self {
            Self::Scheduled { .. } => when.schedule().is_some(),
            Self::PermissionPrompts { .. } => when.answers_prompts(),
            Self::PullRequestMerged { .. } => matches!(when, When::PullRequestMerged { .. }),
            Self::StewardQueue { .. } => when.stewards(),
            Self::Manual { .. } | Self::RetiredCandidateSteward { .. } => false,
        }
    }
}

/// A client from before [`AUTOMATION_TRIGGERS`] is sent a firing permission
/// prompts started as one started by hand, the trigger it knows; one from
/// before [`AUTOMATION_MERGES`] receives a merge firing the same way; and one
/// from before [`AUTOMATION_STEWARD`] or [`STEWARD_QUEUE`] receives a steward
/// firing the same way.
///
/// [`AUTOMATION_TRIGGERS`]: crate::terminal_ipc::AUTOMATION_TRIGGERS
/// [`AUTOMATION_MERGES`]: crate::terminal_ipc::AUTOMATION_MERGES
/// [`AUTOMATION_STEWARD`]: crate::terminal_ipc::AUTOMATION_STEWARD
/// [`STEWARD_QUEUE`]: crate::terminal_ipc::STEWARD_QUEUE
impl Serialize for Trigger {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::PermissionPrompts { request, .. }
                if crate::terminal_ipc::encoding_before(
                    crate::terminal_ipc::AUTOMATION_TRIGGERS,
                ) =>
            {
                Trigger::serialize(&Self::Manual { request: *request }, serializer)
            }
            Self::PullRequestMerged { request, .. }
                if crate::terminal_ipc::encoding_before(crate::terminal_ipc::AUTOMATION_MERGES) =>
            {
                Trigger::serialize(&Self::Manual { request: *request }, serializer)
            }
            Self::RetiredCandidateSteward { attempt, .. }
                if crate::terminal_ipc::encoding_before(
                    crate::terminal_ipc::AUTOMATION_STEWARD,
                ) =>
            {
                Trigger::serialize(&Self::Manual { request: *attempt }, serializer)
            }
            Self::StewardQueue { attempt, .. }
                if crate::terminal_ipc::encoding_before(crate::terminal_ipc::STEWARD_QUEUE) =>
            {
                Trigger::serialize(&Self::Manual { request: *attempt }, serializer)
            }
            trigger => Trigger::serialize(trigger, serializer),
        }
    }
}

impl<'de> Deserialize<'de> for Trigger {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Trigger::deserialize(deserializer)
    }
}

impl Trigger {
    /// Whether a firing of this kind stops when its automation is turned
    /// off before it starts. One the person started by hand runs anyway.
    pub fn follows_enabled(&self) -> bool {
        !matches!(self, Self::Manual { .. })
    }

    pub fn label(&self) -> &'static str {
        match self {
            Self::Scheduled { .. } => "Scheduled",
            Self::Manual { .. } => "Run manually",
            Self::PermissionPrompts { .. } => "Permission prompt",
            Self::PullRequestMerged { .. } => "Pull request merged",
            Self::RetiredCandidateSteward { .. } => "Candidate steward",
            Self::StewardQueue { .. } => "Steward queue",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FiringState {
    Prechecking,
    Accepted,
    Running,
    Waiting,
    Succeeded,
    Failed,
    Skipped,
    Cancelled,
    Interrupted,
}

impl FiringState {
    pub fn is_active(self) -> bool {
        matches!(
            self,
            Self::Prechecking | Self::Accepted | Self::Running | Self::Waiting
        )
    }

    /// How the state reads to a person. A firing's own
    /// [`Firing::state_label`] also says what it waits for. One that succeeded
    /// reads as finished: its turn ended, which says nothing of whether the
    /// agent did what it was asked.
    pub fn label(self) -> &'static str {
        match self {
            Self::Prechecking => "Checking",
            Self::Accepted => "Queued",
            Self::Running => "Running",
            Self::Waiting => "Waiting for input",
            Self::Succeeded => "Finished",
            Self::Failed => "Failed",
            Self::Skipped => "Skipped",
            Self::Cancelled => "Cancelled",
            Self::Interrupted => "Outcome unknown",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkipReason {
    PrecheckExit,
    MissedDeadline,
    Overlap,
    Capacity,
    DefinitionChanged,
    Disabled,
}

impl SkipReason {
    /// Why the run never started, as a person reads it wherever one is told of.
    pub fn why(&self) -> &'static str {
        match self {
            Self::PrecheckExit => "Its first command said not to run.",
            Self::MissedDeadline => {
                "cagents couldn't start it in time, as when this computer is asleep or off."
            }
            Self::Overlap => "The run before it hadn't finished.",
            Self::Capacity => "Too many automations were running their first command at once.",
            Self::DefinitionChanged => {
                "The automation was changed or paused, or its project was closed, before it could start."
            }
            Self::Disabled => "The automation was off.",
        }
    }
}

/// Actual consecutive scheduled skips, not an estimate of missed downtime slots.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkippedOccurrences {
    pub count: u64,
    pub first_occurrence_ms: u64,
    pub last_occurrence_ms: u64,
}

/// Detailed settled history is bounded independently of unresolved ownership
/// and compact lifetime manual-request replay proofs.
pub const HISTORY_RETAINED_ROWS: usize = 500;
pub const REMOVED_HISTORY_RETENTION_DAYS: u64 = 30;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(remote = "Self")]
pub struct Firing {
    pub id: Uuid,
    pub automation: Uuid,
    /// Presentation at acceptance, independent of the execution revision.
    #[serde(default)]
    pub name: String,
    pub revision: u64,
    pub trigger: Trigger,
    pub state: FiringState,
    /// A terminal result still owns the automation until its provider is
    /// proved closed or the exact retained conversation settles.
    pub release_pending: bool,
    /// An explicit precheck cancellation fences later provider acceptance even
    /// if the shell's successful receipt raced with the cancellation request.
    pub cancel_requested: bool,
    pub created_ms: u64,
    pub started_ms: Option<u64>,
    pub finished_ms: Option<u64>,
    pub agent: Option<AgentId>,
    pub run: Option<RunId>,
    pub skip: Option<SkipReason>,
    /// Bounded process/validation diagnostic, never a duplicate transcript.
    pub diagnostic: Option<String>,
    /// First identity/name remain stable; trigger and finish time describe the
    /// most recent exact occurrence. Legacy and unenumerated downtime rows use None.
    #[serde(default)]
    pub skipped_occurrences: Option<SkippedOccurrences>,
    /// The account its run went to last, and why. None before it has a run,
    /// and for one from before this was recorded.
    ///
    /// Carried only as JSON: the positional layout older peers read has no
    /// place for it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<RunAccount>,
    /// How what its run said reads on a line, for a page of runs. Read from
    /// the run for each page rather than saved, and carried as
    /// [`Self::account`] is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub said: Option<String>,
    /// What kept it from starting, when that paused the automation. Carried as
    /// [`Self::account`] is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stopped_by: Option<StartProblem>,
    /// What the saved command it ran was called then. Carried as
    /// [`Self::account`] is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    /// The revision of that command which whoever started it by hand had
    /// read. It starts on no other, however long it waits. Carried as
    /// [`Self::account`] is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agreed_command: Option<u64>,
    /// Human-readable source label for external or command-triggered runs.
    /// Carried only as JSON.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger_source: Option<String>,
    /// Which trigger started it, as [`Definition::trigger`] of its revision
    /// has it. None for one started by hand, and for one from before this was
    /// recorded. Carried as [`Self::account`] is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger_id: Option<TriggerId>,
}

/// The account a run went to, and why it was that one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunAccount {
    pub account: AccountId,
    pub reason: AccountReason,
    /// The account it would have used, or was using, which could take no more
    /// work.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instead_of: Option<LeftAccount>,
    /// Whether each use of the account might be billed when the run went
    /// there, so that held work goes on by itself only where that is so
    /// still. `None` where nothing said so.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub billed: Option<bool>,
    /// What is said of the run's model or effort where the account's list
    /// lacked it when the run went there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unlisted: Option<String>,
}

/// An account a run left, or did not start on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeftAccount {
    pub account: AccountId,
    /// What kept the work from it, where that is known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub because: Option<LeftBecause>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LeftBecause {
    Usage,
    SignIn,
    Capacity,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccountReason {
    /// The automation names it.
    Chosen,
    /// New work in its project starts on it.
    Default,
    /// The run went on in the automation's agent, which was on it.
    SameAgent,
    /// It was compared with the provider's other accounts.
    Routed(crate::commands::RoutingReason),
}

impl RunAccount {
    /// The account as `name` has it, with why the run went there: what follows
    /// "Ran on".
    fn describe(&self, name: impl Fn(&AccountId) -> String) -> String {
        use crate::commands::RoutingReason;
        let mut says = name(&self.account);
        let capacity = match &self.reason {
            AccountReason::Routed(RoutingReason::Capacity {
                remaining_basis_points,
                safe,
                ..
            }) => {
                says.push_str(&format!(
                    " with {}% left when it started",
                    (remaining_basis_points + 50) / 100
                ));
                Some(*safe)
            }
            _ => None,
        };
        if let Some(left) = &self.instead_of {
            let why = match left.because {
                Some(LeftBecause::Usage) => "was out of usage",
                Some(LeftBecause::SignIn) => "was signed out",
                Some(LeftBecause::Capacity) => "had no capacity for the model",
                None => "could take no more work",
            };
            return format!("{says}, because {} {why}.", name(&left.account));
        }
        let why = match (&self.reason, capacity) {
            (_, Some(true)) => ", which would most likely have gone unused".into(),
            (_, Some(false)) => {
                ". Every account may run out, and this one holds up the least work".into()
            }
            (AccountReason::Chosen, _) => ", the account this automation names".into(),
            (AccountReason::Default, _) => ", the account new chats in its project use".into(),
            (AccountReason::SameAgent, _) => ", the account its agent was already on".into(),
            (AccountReason::Routed(reason), _) => format!(": {}", reason.describe()),
        };
        format!("{says}{why}.")
    }
}

/// What a firing reads as while it waits for an agent slot.
pub const AWAITING_AGENT_SLOT: &str = "Waiting for an agent slot";
/// What a firing reads as while its account has no usage left, is signed out,
/// its provider has no capacity for its model, or it can't reach its provider.
/// Its diagnostic opens with the same words, and goes on with which account
/// and until when.
pub const AWAITING_USAGE: &str = "Waiting for usage";
pub const AWAITING_SIGN_IN: &str = "Waiting for a sign-in";
pub const AWAITING_CAPACITY: &str = "Waiting for the model";
pub const AWAITING_CONNECTION: &str = "Waiting for the network";
/// What a firing reads as while its run could not start, with nothing sent
/// yet, and is tried again. Its diagnostic goes on with why.
pub const AWAITING_RETRY: &str = "Trying again";

impl Firing {
    /// The linked computer whose prompts this run decides, by the name it had
    /// here. `None` where they are this computer's own.
    pub fn asked_by(&self) -> Option<&str> {
        matches!(self.trigger, Trigger::PermissionPrompts { .. })
            .then_some(self.trigger_source.as_deref())
            .flatten()
    }

    /// Whether it was skipped because the run before it was asking the person
    /// something.
    pub fn awaited_answer(&self) -> bool {
        self.skip == Some(SkipReason::Overlap)
            && self
                .diagnostic
                .as_deref()
                .is_some_and(|why| why.starts_with(WAITED_FOR_ANSWER))
    }

    /// Whether this firing waits to start: refused a run for the agent
    /// concurrency limit, or for want of a usable account, it keeps its
    /// automation, accepted with no run, until it can have one.
    pub fn awaits_start(&self) -> bool {
        self.state == FiringState::Accepted && self.run.is_none()
    }

    /// Whether its run is over while subagents it left at work may still have
    /// its agent say more: what that said so far isn't what came of the run.
    pub fn awaits_subagents(&self) -> bool {
        self.release_pending
            && self.state == FiringState::Succeeded
            && self
                .diagnostic
                .as_deref()
                .is_some_and(|diagnostic| diagnostic.starts_with(SUBAGENTS_AT_WORK))
    }

    /// What there is to say of it, from its diagnostic. A release that doesn't
    /// know that a run waits for its subagents lets go of the run and leaves
    /// that it does there.
    pub fn note(&self) -> Option<&str> {
        let says = self.diagnostic.as_deref()?;
        let note = if self.awaits_subagents() {
            says
        } else {
            says.strip_prefix(SUBAGENTS_AT_WORK)
                .map_or(says, str::trim_start)
        };
        (!note.is_empty()).then_some(note)
    }

    /// What its run's `result` reports besides, which its note often repeats:
    /// as it is, or after saying that its subagents are at work.
    pub fn also_reported<'a>(&self, result: &'a agent_execution::ResultSummary) -> Option<&'a str> {
        let reported = result.diagnostic.as_deref()?;
        let repeated = self.note().is_some_and(|note| note.ends_with(reported));
        (!repeated).then_some(reported)
    }

    /// Why this firing waits, where it does for something other than its turn:
    /// to start, or to go on after its account or model stopped it.
    pub fn waits_for(&self) -> Option<&'static str> {
        if self.state != FiringState::Accepted {
            return None;
        }
        self.waits_for_account()
            .or_else(|| self.says(AWAITING_RETRY).then_some(AWAITING_RETRY))
            .or_else(|| {
                (self.awaits_start() || self.says(AWAITING_AGENT_SLOT))
                    .then_some(AWAITING_AGENT_SLOT)
            })
    }

    /// As [`waits_for`](Self::waits_for), for a wait that ends with its
    /// account, model or network rather than with a free slot.
    pub fn waits_for_account(&self) -> Option<&'static str> {
        [
            AWAITING_USAGE,
            AWAITING_SIGN_IN,
            AWAITING_CAPACITY,
            AWAITING_CONNECTION,
        ]
        .into_iter()
        .find(|label| self.state == FiringState::Accepted && self.says(label))
    }

    /// Which account its run went to, named as `name` has it, and why.
    pub fn describe_account(&self, name: impl Fn(&AccountId) -> String) -> Option<String> {
        let verb = match self.state {
            FiringState::Running => "Running on",
            state if state.is_active() => "On",
            _ => "Ran on",
        };
        Some(format!("{verb} {}", self.account.as_ref()?.describe(name)))
    }

    /// What is said of its model or effort where the account it went to
    /// doesn't list that.
    pub fn unlisted(&self) -> Option<&str> {
        self.account.as_ref()?.unlisted.as_deref()
    }

    /// Why its run could not start, where it is tried again.
    pub fn retry_cause(&self) -> Option<&str> {
        self.diagnostic
            .as_deref()?
            .strip_prefix(AWAITING_RETRY)?
            .strip_prefix(": ")
    }

    /// Whether its diagnostic opens with `label`.
    fn says(&self, label: &str) -> bool {
        self.diagnostic
            .as_deref()
            .and_then(|diagnostic| diagnostic.strip_prefix(label))
            .is_some_and(|rest| rest.starts_with(':'))
    }

    /// How this firing's state reads to a person: one that waits says what
    /// for, rather than reading as queued to start.
    pub fn state_label(&self) -> &'static str {
        self.waits_for().unwrap_or_else(|| self.state.label())
    }

    /// The doubt about its automation's folder that kept it from starting. It
    /// must be the whole diagnostic, which may also quote what a precheck
    /// printed.
    pub fn folder_doubt(&self) -> Option<StartProblem> {
        let diagnostic = self.diagnostic.as_deref()?;
        StartProblem::folder_doubt(diagnostic)
            .filter(|doubt| diagnostic == doubt.why_paused() || diagnostic == TARGET_REPLACED)
    }

    /// What kept it from starting, when that paused the automation, told from
    /// its diagnostic where the version that saved it recorded less.
    pub fn start_problem(&self) -> Option<StartProblem> {
        self.folder_doubt().or(self.stopped_by)
    }
}

/// How long a run took, or has waited, to the unit a reader would give it in:
/// `41 s`, `14 min`, `2 h 5 min`.
pub fn took(milliseconds: u64) -> String {
    let seconds = milliseconds / 1000;
    match (seconds / 3600, seconds / 60 % 60, seconds % 60) {
        (0, 0, 0) => "less than a second".into(),
        (0, 0, seconds) => format!("{seconds} s"),
        (0, minutes, _) => format!("{minutes} min"),
        (hours, 0, _) => format!("{hours} h"),
        (hours, minutes, _) => format!("{hours} h {minutes} min"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_schedule_reads_as_words_and_a_cron_without_them_as_its_expression() {
        for (pattern, said) in [
            (SchedulePattern::Hourly { minute: 5 }, "Every hour at :05"),
            (
                SchedulePattern::Weekdays { hour: 8, minute: 0 },
                "Weekdays at 08:00",
            ),
            (
                SchedulePattern::Weekly {
                    weekday: 1,
                    hour: 10,
                    minute: 15,
                },
                "Every Monday at 10:15",
            ),
            (
                SchedulePattern::Weekly {
                    weekday: 7,
                    hour: 20,
                    minute: 0,
                },
                "Every Sunday at 20:00",
            ),
            (
                SchedulePattern::Weekly {
                    weekday: 8,
                    hour: 20,
                    minute: 0,
                },
                "Invalid schedule",
            ),
            (
                SchedulePattern::Cron {
                    expression: "0  9 * * 1-5".into(),
                },
                "Weekdays at 09:00",
            ),
            (
                SchedulePattern::Cron {
                    expression: "0 9 1 * 1".into(),
                },
                "Cron 0 9 1 * 1",
            ),
            (
                SchedulePattern::Cron {
                    expression: "0 9 * *".into(),
                },
                "Invalid schedule",
            ),
        ] {
            assert_eq!(pattern.phrase(), said);
        }
    }

    #[test]
    fn how_long_a_run_took_reads_in_one_or_two_units() {
        for (milliseconds, said) in [
            (400, "less than a second"),
            (41_900, "41 s"),
            (14 * 60_000 + 59_000, "14 min"),
            (3_600_000, "1 h"),
            (2 * 3_600_000 + 5 * 60_000, "2 h 5 min"),
        ] {
            assert_eq!(took(milliseconds), said);
        }
    }

    #[test]
    fn a_run_whose_turn_ended_reads_as_finished_and_keeps_its_saved_state() {
        assert_eq!(FiringState::Succeeded.label(), "Finished");
        assert_eq!(
            serde_json::to_value(FiringState::Succeeded).unwrap(),
            "succeeded"
        );
    }

    #[test]
    fn what_a_bot_does_leaves_out_how_it_looks_and_its_model() {
        let target = agent_execution::Target {
            repository: "/repo".into(),
            directory: "/repo".into(),
            placement: None,
        };
        let definition = builtin::default(builtin::PERMISSION_REVIEWER, target).unwrap();
        let folder = DirectoryIdentity {
            device: 1,
            inode: 2,
        };
        let agreed = definition.what_it_does(&folder);
        assert_ne!(
            agreed,
            definition.what_it_does(&DirectoryIdentity {
                device: 1,
                inode: 3
            }),
        );
        let changes = |change: fn(&mut Definition)| {
            let mut changed = definition.clone();
            change(&mut changed);
            assert_ne!(changed, definition);
            changed.what_it_does(&folder) != agreed
        };
        assert!(!changes(|it| it.name.push('!')));
        assert!(!changes(|it| it.bot.pinned = true));
        assert!(!changes(|it| it.agent.model = Some("another".into())));
        assert!(!changes(|it| it.reuse_minutes = Some(17)));
        assert!(changes(|it| it.session_mode = SessionMode::Fresh));
        assert!(changes(|it| it.prompt.push('!')));
        assert!(changes(
            |it| it.agent.permission_mode = Some("another".into())
        ));
        assert!(changes(|it| it.agent.target.directory = "/other".into()));
        assert!(changes(|it| {
            it.agent.target.placement = Some(agent_execution::Placement::Channel(
                crate::model::ChannelId::new(),
            ));
        }));
        assert!(changes(|it| {
            it.when = When::PermissionPrompt {
                scope: PromptScope::Project,
            }
        }));
        assert!(changes(|it| {
            it.bot.extra_triggers.push(When::External { label: None });
        }));
        assert!(changes(|it| {
            it.command = Some(CommandChoice {
                id: Uuid::nil(),
                name: String::new(),
                revision: None,
                input: None,
                question: None,
            });
        }));
    }

    #[test]
    fn a_scheduled_definition_keeps_its_saved_shape_and_an_event_names_itself() {
        let target = agent_execution::Target {
            repository: "/repo".into(),
            directory: "/repo".into(),
            placement: None,
        };
        let mut definition = builtin::default(builtin::PERMISSION_REVIEWER, target).unwrap();
        let event = serde_json::to_value(&definition).unwrap();
        assert_eq!(event["permission_prompt"]["scope"], "everywhere");
        assert!(event.get("schedule").is_none() && event.get("when").is_none());
        assert_eq!(
            serde_json::from_value::<Definition>(event).unwrap(),
            definition
        );

        // The shape every definition had before events, as saved rows,
        // definition files and older peers' JSON hold it.
        let schedule = Schedule {
            pattern: SchedulePattern::Daily { hour: 9, minute: 0 },
            timezone: "UTC".into(),
        };
        definition.when = When::Schedule(schedule.clone());
        definition.builtin = None;
        let saved = serde_json::to_value(&definition).unwrap();
        assert_eq!(saved["schedule"], serde_json::to_value(&schedule).unwrap());
        assert!(saved.get("permission_prompt").is_none() && saved.get("when").is_none());
        assert_eq!(
            serde_json::from_value::<Definition>(saved).unwrap(),
            definition
        );
    }

    /// 0.2.25 and before read only the mode and the minutes, and a record or a
    /// message of theirs has nothing else.
    #[test]
    fn a_chat_kept_until_its_cache_expires_is_one_kept_30_minutes_to_an_older_version() {
        let target = agent_execution::Target {
            repository: "/repo".into(),
            directory: "/repo".into(),
            placement: None,
        };
        let reviewer = builtin::default(builtin::PERMISSION_REVIEWER, target).unwrap();
        let mut bot = reviewer.clone();
        bot.builtin = None;
        for (keeps, mode, minutes, until) in [
            (KeepsChat::UntilCacheExpires, "reuse", Some(30), Some(true)),
            (KeepsChat::Minutes(30), "reuse", Some(30), Some(false)),
            (KeepsChat::Minutes(45), "reuse", Some(45), None),
            (KeepsChat::Always, "reuse", None, None),
            (KeepsChat::Never, "fresh", None, None),
        ] {
            bot.keep_chat(keeps);
            assert_eq!(bot.keeps_chat(), keeps);
            bot.validate().unwrap();
            let mut json = serde_json::to_value(&bot).unwrap();
            assert_eq!(json["session_mode"], mode);
            let said = |field: &str| json.get(field).cloned().unwrap_or_default();
            assert_eq!(said("reuse_minutes"), serde_json::json!(minutes));
            assert_eq!(said("until_cache_expires"), serde_json::json!(until));
            let read: Definition = serde_json::from_value(json.clone()).unwrap();
            assert_eq!(read, bot);

            // Sent back by one of them, it is as it was.
            json.as_object_mut().unwrap().remove("until_cache_expires");
            let mut sent: Definition = serde_json::from_value(json).unwrap();
            assert!(sent.saved_as(&bot));
            sent.settle_chat(Some(&bot));
            assert_eq!(sent, bot);
        }

        // What it says of another time than it goes with means nothing, as
        // after someone chose one there.
        bot.keep_chat(KeepsChat::UntilCacheExpires);
        bot.reuse_minutes = Some(60);
        assert_eq!(bot.keeps_chat(), KeepsChat::Minutes(60));
        bot.reuse_minutes = None;
        assert_eq!(bot.keeps_chat(), KeepsChat::Always);

        // Only the reviewer came with 30 minutes nobody chose.
        assert_eq!(reviewer.bot.until_cache_expires, None);
        assert_eq!(reviewer.keeps_chat(), KeepsChat::UntilCacheExpires);
        let mut another = reviewer;
        another.builtin = None;
        assert_eq!(another.keeps_chat(), KeepsChat::Minutes(30));
    }

    #[test]
    fn a_reuse_time_needs_a_reused_agent_and_stays_off_the_positional_wire() {
        let mut definition = builtin::default(
            builtin::PERMISSION_REVIEWER,
            agent_execution::Target {
                repository: "/repo".into(),
                directory: "/repo".into(),
                placement: None,
            },
        )
        .unwrap();
        definition.builtin = None;
        definition.when = When::Schedule(Schedule {
            pattern: SchedulePattern::Daily { hour: 9, minute: 0 },
            timezone: "UTC".into(),
        });
        definition.validate().unwrap();
        for minutes in [0, MAX_REUSE_MINUTES + 1] {
            definition.reuse_minutes = Some(minutes);
            assert!(definition.validate().is_err(), "{minutes} minutes");
        }
        definition.reuse_minutes = Some(MAX_REUSE_MINUTES);
        definition.validate().unwrap();
        definition.session_mode = SessionMode::Fresh;
        assert!(definition.validate().is_err(), "only a reused agent ages");
        definition.session_mode = SessionMode::Reuse;

        let saved = serde_json::to_value(&definition).unwrap();
        assert_eq!(saved["reuse_minutes"], MAX_REUSE_MINUTES);
        assert_eq!(
            serde_json::from_value::<Definition>(saved).unwrap(),
            definition
        );
        // An older peer's positional layout is unchanged: it neither sees
        // the reuse time nor shifts what follows it.
        let mut without = definition.clone();
        without.reuse_minutes = None;
        let positional = postcard::to_allocvec(&definition).unwrap();
        assert_eq!(positional, postcard::to_allocvec(&without).unwrap());
        let mut read = postcard::from_bytes::<Definition>(&positional).unwrap();
        assert_eq!(read.reuse_minutes, None);
        read.visibility = without.visibility;
        assert_eq!(read, without);
    }

    /// A saved command is refused where nothing could follow it, and a copy of
    /// its instructions stands in for it wherever it isn't known.
    #[test]
    fn a_saved_command_is_carried_beside_its_instructions() {
        let target = agent_execution::Target {
            repository: "/repo".into(),
            directory: "/repo".into(),
            placement: None,
        };
        let plain = builtin::default(builtin::MERGED_WORKTREES, target).unwrap();
        assert!(
            serde_json::to_value(&plain)
                .unwrap()
                .get("command")
                .is_none()
        );
        let mut runs = plain.clone();
        runs.command = Some(CommandChoice {
            id: Uuid::from_u128(7),
            name: "Tidy up".into(),
            revision: Some(1),
            input: None,
            question: None,
        });
        runs.validate().unwrap();
        assert!(!runs.same_execution_as(&plain));
        let mut reworded = runs.clone();
        reworded.prompt = "Tidy up differently".into();
        reworded.command.as_mut().unwrap().name = "Tidy".into();
        assert!(reworded.same_execution_as(&runs));
        assert!(reworded.saved_as(&runs) && !plain.saved_as(&runs));
        // Left out, a visibility is filled in; another one is a change.
        for definition in [&plain, &runs] {
            let mut sent = definition.clone();
            sent.visibility = None;
            assert!(sent.saved_as(definition));
            sent.visibility = Some(Visibility::Headless);
            assert!(!sent.saved_as(definition));
        }
        let saved = serde_json::to_value(&runs).unwrap();
        assert_eq!(serde_json::from_value::<Definition>(saved).unwrap(), runs);

        runs.command.as_mut().unwrap().input = Some(" ".into());
        assert!(runs.validate().is_err());
        runs.command.as_mut().unwrap().input = None;
        runs.when = When::PermissionPrompt {
            scope: PromptScope::Project,
        };
        assert!(runs.validate().unwrap_err().contains("saved command"));
    }

    /// Whether an account was chosen is kept only where it was, so that one
    /// saved before reads as it was written, and an older cagents reads what
    /// this one writes.
    #[test]
    fn an_account_is_chosen_once_someone_names_another() {
        let target = agent_execution::Target {
            repository: "/repo".into(),
            directory: "/repo".into(),
            placement: None,
        };
        let auto = builtin::default(builtin::MERGED_WORKTREES, target).unwrap();
        let named = |key: &str, chosen| {
            let mut definition = auto.clone();
            definition.agent.account = Some(key.parse().unwrap());
            definition.account_chosen = chosen;
            definition
        };
        let (older, chosen) = (named("codex/system", false), named("codex/system", true));
        let other = named("codex/5f0f3c1e-6d0f-4c3b-9d25-2f0f6f9b1a11", false);
        assert_eq!(auto.hold(), Some(Hold::Preferred));
        assert_eq!(older.hold(), None);
        assert_eq!(chosen.hold(), Some(Hold::Pinned));
        for (sent, saved, expected) in [
            (&older, None, true),
            (&older, Some(&older), false),
            (&chosen, Some(&older), true),
            // A peer from before this drops it from what it saves.
            (&older, Some(&chosen), true),
            (&other, Some(&older), true),
            (&older, Some(&auto), true),
            (&auto, Some(&chosen), false),
            (&auto, None, false),
        ] {
            let mut settled = sent.clone();
            settled.settle_account(saved);
            assert_eq!(settled.account_chosen, expected, "{sent:?} over {saved:?}");
        }
        assert!(!chosen.same_execution_as(&older));

        let saved = serde_json::to_value(&older).unwrap();
        assert!(saved.get("account_chosen").is_none());
        assert_eq!(serde_json::from_value::<Definition>(saved).unwrap(), older);
        let mut saved = serde_json::to_value(&chosen).unwrap();
        assert_eq!(
            serde_json::from_value::<Definition>(saved.clone()).unwrap(),
            chosen
        );
        // A key this cagents doesn't know, as this one is to an older.
        saved["kept_later"] = true.into();
        assert_eq!(serde_json::from_value::<Definition>(saved).unwrap(), chosen);
        let positional = |definition: &Definition| {
            let mut definition = definition.clone();
            definition.when = When::Schedule(Schedule {
                pattern: SchedulePattern::Daily { hour: 9, minute: 0 },
                timezone: "UTC".into(),
            });
            postcard::to_allocvec(&definition).unwrap()
        };
        assert_eq!(positional(&chosen), positional(&older));
    }

    #[test]
    fn schedule_and_firing_identity_roundtrip_on_the_shared_wire() {
        let schedule = Schedule {
            pattern: SchedulePattern::Weekly {
                weekday: 2,
                hour: 9,
                minute: 30,
            },
            timezone: "America/Vancouver".into(),
        };
        let trigger = Trigger::Scheduled {
            occurrence: Occurrence {
                due_ms: 1_790_000_000_000,
                local: "2026-09-29T09:30".into(),
            },
        };
        let bytes = postcard::to_allocvec(&(schedule.clone(), trigger.clone())).unwrap();
        assert_eq!(
            postcard::from_bytes::<(Schedule, Trigger)>(&bytes).unwrap(),
            (schedule, trigger)
        );
    }

    #[test]
    fn lifecycle_audit_roundtrips_nonempty_receipts_and_cursor_on_shared_wire() {
        let id = Uuid::new_v4();
        let request = Request::Audit {
            id,
            before: Some(42),
            limit: 37,
        };
        assert_eq!(
            postcard::from_bytes::<Request>(&postcard::to_allocvec(&request).unwrap()).unwrap(),
            request
        );
        let response = Response::Audit(LifecyclePage {
            events: vec![LifecycleEvent {
                sequence: 41,
                automation: id,
                revision: 7,
                occurred_ms: 100,
                cause: LifecycleCause::ReleaseBlocked,
                actor: LifecycleActor::System,
                enabled: false,
                blocked: true,
                firing: Some(Uuid::new_v4()),
            }],
            next: Some(41),
            earlier_events_unavailable: true,
        });
        assert_eq!(
            postcard::from_bytes::<Response>(&postcard::to_allocvec(&response).unwrap()).unwrap(),
            response
        );
        assert_eq!(
            serde_json::from_value::<Response>(serde_json::to_value(&response).unwrap()).unwrap(),
            response
        );
    }

    #[test]
    fn requested_by_is_saved_but_leaves_the_ipc_layout_and_older_records_alone() {
        let automation = Automation {
            id: Uuid::from_u128(1),
            revision: 2,
            execution_revision: 2,
            definition: Definition {
                name: "Nightly".into(),
                prompt: "Review".into(),
                agent: agent_execution::Spec {
                    provider: crate::agent::Provider::Codex,
                    account: None,
                    target: agent_execution::Target {
                        repository: "/repo".into(),
                        directory: "/repo".into(),
                        placement: None,
                    },
                    surface: agent_execution::Surface::Chat,
                    model: None,
                    permission_mode: None,
                    reasoning_effort: None,
                },
                when: When::Schedule(Schedule {
                    pattern: SchedulePattern::Daily { hour: 9, minute: 0 },
                    timezone: "UTC".into(),
                }),
                session_mode: SessionMode::Fresh,
                reuse_minutes: None,
                account_chosen: false,
                command: None,
                precheck: None,
                visibility: Some(Visibility::Headless),
                builtin: None,
                bot: Default::default(),
            },
            target_identity: DirectoryIdentity {
                device: 1,
                inode: 2,
            },
            enabled: true,
            created_ms: 3,
            updated_ms: 4,
            next: None,
            active_firing: None,
            reuse_agent: None,
            channel: None,
            blocked: None,
            requested_by: None,
            changed_by: None,
            also_active: Vec::new(),
            paused_because: None,
            trigger_notes: Vec::new(),
        };
        let requested = Automation {
            requested_by: Some(agent_execution::Lineage(crate::model::TerminalId::new())),
            ..automation.clone()
        };
        // The positional IPC layout is the one older peers decode.
        let unrequested = postcard::to_allocvec(&automation).unwrap();
        assert_eq!(postcard::to_allocvec(&requested).unwrap(), unrequested);
        // The baseline layout has no visibility, as before.
        let mut baseline = automation.clone();
        baseline.definition.visibility = None;
        assert_eq!(
            postcard::from_bytes::<Automation>(&unrequested).unwrap(),
            baseline
        );
        // Saved records keep it, and older records without it still load.
        let saved = serde_json::to_value(&requested).unwrap();
        assert_eq!(
            saved["requested_by"],
            serde_json::to_value(requested.requested_by).unwrap()
        );
        assert_eq!(
            serde_json::from_value::<Automation>(saved).unwrap(),
            requested
        );
        let legacy = serde_json::to_value(&automation).unwrap();
        assert!(legacy.get("requested_by").is_none());
        assert_eq!(
            serde_json::from_value::<Automation>(legacy).unwrap(),
            automation
        );
    }

    #[test]
    fn presets_expand_to_minute_cron_with_explicit_weekday_order() {
        assert_eq!(
            SchedulePattern::Weekly {
                weekday: 7,
                hour: 8,
                minute: 30
            }
            .expression()
            .unwrap(),
            "30 8 * * 0"
        );
        assert_eq!(
            SchedulePattern::Weekdays { hour: 9, minute: 0 }
                .expression()
                .unwrap(),
            "0 9 * * 1-5"
        );
        assert!(SchedulePattern::Hourly { minute: 60 }.expression().is_err());
        assert!(
            SchedulePattern::Weekly {
                weekday: 0,
                hour: 0,
                minute: 0
            }
            .expression()
            .is_err()
        );
        assert!(
            SchedulePattern::Cron {
                expression: "0 * * * * *".into()
            }
            .expression()
            .is_err()
        );
    }

    fn daily(hour: u8) -> When {
        When::Schedule(Schedule {
            pattern: SchedulePattern::Daily { hour, minute: 0 },
            timezone: "UTC".into(),
        })
    }

    fn external(label: &str) -> When {
        When::External {
            label: Some(label.into()),
        }
    }

    /// A bot on `triggers`, as the daemon first saves it.
    fn starts_on(triggers: &[When]) -> Definition {
        let target = agent_execution::Target {
            repository: "/repo".into(),
            directory: "/repo".into(),
            placement: None,
        };
        let mut definition = builtin::default(builtin::MERGED_WORKTREES, target).unwrap();
        definition.builtin = None;
        definition.when = triggers[0].clone();
        definition.bot.extra_triggers = triggers[1..].to_vec();
        definition.settle_triggers(None);
        definition
    }

    fn ids(definition: &Definition) -> Vec<(TriggerId, String)> {
        definition
            .triggers()
            .map(|(id, when)| (id, when.trigger_summary()))
            .collect()
    }

    fn named(expected: &[(TriggerId, &When)]) -> Vec<(TriggerId, String)> {
        expected
            .iter()
            .map(|(id, when)| (*id, when.trigger_summary()))
            .collect()
    }

    #[test]
    fn a_trigger_keeps_its_id_while_others_are_added_edited_and_removed() {
        let (nine, ten, ci) = (daily(9), daily(10), external("CI"));
        let saved = starts_on(&[nine.clone(), ci.clone()]);
        let json = serde_json::to_string(&saved).unwrap();
        assert!(!json.contains("trigger_id"), "as earlier releases saved it");

        let mut edited = saved.clone();
        edited.edit_trigger(1, ten.clone()).unwrap();
        edited.settle_triggers(Some(&saved));
        assert_eq!(ids(&edited), named(&[(1, &ten), (2, &ci)]));

        // Another kind of trigger, too, is an edit of the same one.
        edited.edit_trigger(2, daily(12)).unwrap();
        edited.settle_triggers(Some(&saved));
        assert_eq!(ids(&edited), named(&[(1, &ten), (2, &daily(12))]));

        // The first can go like any other, and the next is the first then.
        let mut removed = saved.clone();
        removed.remove_trigger(1).unwrap();
        removed.settle_triggers(Some(&saved));
        assert_eq!(ids(&removed), named(&[(2, &ci)]));
        assert!(removed.remove_trigger(2).is_err(), "one has to be left");
        assert!(removed.edit_trigger(1, nine.clone()).is_err());

        // An ID is never given twice, not even that of the last trigger.
        let mut again = saved.clone();
        again.remove_trigger(2).unwrap();
        again.settle_triggers(Some(&saved));
        let kept: Definition =
            serde_json::from_str(&serde_json::to_string(&again).unwrap()).unwrap();
        assert_eq!(kept, again);
        let mut added = kept.clone();
        assert_eq!(added.add_trigger(ci.clone()), Ok(3));
        added.settle_triggers(Some(&kept));
        assert_eq!(ids(&added), named(&[(1, &nine), (3, &ci)]));
        assert!(added.add_trigger(nine).is_err(), "it has that one");
    }

    #[test]
    fn a_writer_that_knows_no_ids_leaves_each_trigger_the_one_it_was() {
        let (nine, ten, ci, chat) = (daily(9), daily(10), external("CI"), external("chat"));
        let mut saved = starts_on(&[nine.clone(), ci.clone(), chat.clone()]);
        let first = saved.clone();
        saved.remove_trigger(1).unwrap();
        saved.settle_triggers(Some(&first));
        let second = saved.clone();
        saved.add_trigger(nine.clone()).unwrap();
        saved.settle_triggers(Some(&second));
        assert_eq!(ids(&saved), named(&[(2, &ci), (3, &chat), (4, &nine)]));

        let sent = |triggers: &[When]| {
            let mut sent = starts_on(triggers);
            assert!(sent.saved_as(&sent));
            sent.settle_triggers(Some(&saved));
            ids(&sent)
        };
        let same = [ci.clone(), chat.clone(), nine.clone()];
        assert_eq!(sent(&same), ids(&saved));
        // In another order, one edited, one gone and one more.
        assert_eq!(
            sent(&[nine.clone(), ci.clone(), chat.clone()]),
            named(&[(4, &nine), (2, &ci), (3, &chat)])
        );
        assert_eq!(
            sent(&[ci.clone(), chat.clone(), ten.clone()]),
            named(&[(2, &ci), (3, &chat), (4, &ten)])
        );
        assert_eq!(
            sent(&[ci.clone(), ten.clone()]),
            named(&[(2, &ci), (4, &ten)])
        );
        assert_eq!(
            sent(&[ci.clone(), chat.clone(), nine.clone(), ten.clone()]),
            named(&[(2, &ci), (3, &chat), (4, &nine), (5, &ten)])
        );

        // IDs that a release without them left beside other triggers say
        // nothing.
        let mut stale = saved.clone();
        stale.bot.extra_triggers.pop();
        stale.settle_triggers(Some(&saved));
        assert_eq!(ids(&stale), named(&[(2, &ci), (3, &chat)]));
    }

    #[test]
    fn a_bot_takes_triggers_of_any_kinds_together_with_the_limits_of_each() {
        let everywhere = PromptScope::Everywhere;
        let prompts = When::PermissionPrompt { scope: everywhere };
        let merges = When::PullRequestMerged { scope: everywhere };
        let queue = When::StewardQueue {
            scope: everywhere,
            at_once: 3,
        };
        let mut bot = starts_on(&[
            prompts.clone(),
            When::PermissionPrompt {
                scope: PromptScope::Project,
            },
            daily(9),
            merges.clone(),
            queue.clone(),
            external("CI"),
        ]);
        bot.validate().unwrap();
        assert!(bot.combines_triggers());
        assert!(!bot.only_answers_prompts());
        assert!(starts_on(&[prompts.clone()]).only_answers_prompts());
        assert!(!bot.answers_everywhere(), "its schedule is a project's");
        assert!(starts_on(&[prompts.clone(), merges.clone()]).answers_everywhere());
        assert!(!starts_on(&[daily(9), external("CI")]).combines_triggers());

        // Each trigger's limits hold in whichever place it is.
        for first in [&prompts, &queue] {
            for triggers in [[first.clone(), daily(9)], [daily(9), first.clone()]] {
                let mut checked = starts_on(&triggers);
                checked.precheck = Some(Precheck {
                    command: "true".into(),
                    timeout_seconds: 5,
                });
                assert!(checked.validate().is_err());
            }
        }
        bot.bot.project_agnostic = true;
        assert!(bot.validate().is_err(), "it has no project of its own");
        bot.remove_trigger(2).unwrap();
        bot.validate().unwrap();
    }

    #[test]
    fn only_what_starts_a_bot_tells_an_edit_of_its_triggers() {
        let saved = starts_on(&[daily(9)]);
        let mut edited = saved.clone();
        edited.name = "Another name".into();
        assert!(!edited.only_starts_unlike(&saved));
        edited.add_trigger(external("CI")).unwrap();
        assert!(edited.only_starts_unlike(&saved));
        edited.prompt.push_str(" Also this.");
        assert!(!edited.only_starts_unlike(&saved));
    }

    #[test]
    fn bot_options_and_arbitrary_triggers_roundtrip_and_validate() {
        let mut definition = builtin::default(
            builtin::PERMISSION_REVIEWER,
            agent_execution::Target {
                repository: "/bots/whatsapp".into(),
                directory: "/bots/whatsapp".into(),
                placement: None,
            },
        )
        .unwrap();
        definition.when = When::External {
            label: Some("WhatsApp @ai bridge".into()),
        };
        definition.bot = BotOptions {
            pinned: true,
            project_agnostic: true,
            extra_triggers: vec![When::ShellCommand {
                command: "wacli-poll --unread".into(),
                interval_seconds: 30,
                timeout_seconds: 15,
            }],
            ..Default::default()
        };
        definition.validate().unwrap();
        let json = serde_json::to_string(&definition).unwrap();
        let decoded: Definition = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, definition);
        assert_eq!(definition.all_triggers().count(), 2);

        // Pinning is presentation-only and preserves execution identity.
        let mut unpinned = definition.clone();
        unpinned.bot.pinned = false;
        assert!(definition.same_execution_as(&unpinned));

        // Changing project_agnostic or extra_triggers is a material execution change.
        let mut scoped = definition.clone();
        scoped.bot.project_agnostic = false;
        assert!(!definition.same_execution_as(&scoped));

        // Interval below minimum is rejected.
        let mut too_fast = definition.clone();
        too_fast.bot.extra_triggers = vec![When::ShellCommand {
            command: "true".into(),
            interval_seconds: 1,
            timeout_seconds: 5,
        }];
        assert!(too_fast.validate().is_err());

        // ExternalTrigger::validate checks raw source length and control chars without trimming.
        let padded_source = ExternalTrigger {
            input: Some("ok".into()),
            source: Some(" ".repeat(MAX_TRIGGER_SOURCE_BYTES + 1)),
        };
        assert!(padded_source.validate().is_err());
        let newline_source = ExternalTrigger {
            input: None,
            source: Some("\nwacli-ai\n".into()),
        };
        assert!(newline_source.validate().is_err());

        // Multi-line shell command summary appends an ellipsis and 0s does not format as 0h.
        let multiline = When::ShellCommand {
            command: "# check unread\nrm -rf ~".into(),
            interval_seconds: 60,
            timeout_seconds: 10,
        };
        assert_eq!(multiline.trigger_summary(), "Every 1m · # check unread…");
        let zero = When::ShellCommand {
            command: "true".into(),
            interval_seconds: 0,
            timeout_seconds: 10,
        };
        assert_eq!(zero.trigger_summary(), "Every 0s · true");
        let hiding = When::ShellCommand {
            command: "true\u{a0}\u{202e}".into(),
            interval_seconds: 60,
            timeout_seconds: 10,
        };
        assert_eq!(hiding.trigger_summary(), "Every 1m · true\\u{a0}\\u{202e}");

        // saved_as matches when daemon assigns a persistent workspace dir to a project-agnostic bot.
        let mut unsent_empty = definition.clone();
        unsent_empty.agent.target.directory = std::path::PathBuf::new();
        unsent_empty.agent.target.repository = std::path::PathBuf::new();
        let mut saved = definition.clone();
        saved.agent.target.directory =
            std::path::PathBuf::from("/data/bots/00000000-0000-0000-0000-000000000001");
        saved.agent.target.repository = saved.agent.target.directory.clone();
        assert!(unsent_empty.saved_as(&saved));
    }
}

/// List rows intentionally omit prompts and shell commands. Listing hundreds
/// of automations must not deserialize every full execution definition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(remote = "Self")]
pub struct Summary {
    pub id: Uuid,
    pub revision: u64,
    pub name: String,
    pub provider: crate::agent::Provider,
    pub directory: std::path::PathBuf,
    pub enabled: bool,
    pub next: Option<Occurrence>,
    pub active_firing: Option<Uuid>,
    pub last_state: Option<FiringState>,
    /// What its active run waits for, as [`Firing::waits_for`] has it. Read
    /// from that run for each list rather than saved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting: Option<String>,
    pub blocked: Option<String>,
    /// As [`Automation::paused_because`] has it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paused_because: Option<String>,
    /// Why its last run failed, if it did. Read from that run for each list.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed_because: Option<String>,
    /// As [`Automation::trigger_notes`] has it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub trigger_notes: Vec<TriggerNote>,
    #[serde(default)]
    pub visibility: Visibility,
    /// What starts it, when an event does rather than a schedule.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event: Option<When>,
    /// What starts it besides its first trigger, which `event` or `next` and
    /// `trigger_label` tell of, without the shell commands.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub other_triggers: Vec<When>,
    /// The built-in it began as, if it is one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub builtin: Option<builtin::Reference>,
    /// The saved command it runs, if it runs one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<Uuid>,
    /// Whether this bot is pinned in the sidebar's Bots section.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pinned: bool,
    /// Whether this bot runs in a project-agnostic workspace.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub project_agnostic: bool,
    /// Concise summary of the primary trigger for sidebar & Bot Mode rows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger_label: Option<String>,
    /// Total number of triggers attached to this bot.
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub trigger_count: usize,
    /// Active channel owned by this bot, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel: Option<ChannelId>,
    /// Whether [`Self::channel`] was made for its runs, rather than chosen
    /// for them. Absent from a daemon that doesn't say.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub own_channel: bool,
    /// Reused persistent agent owned by this bot, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reuse_agent: Option<AgentId>,
    /// As [`Definition::can_run_manually`] has it. Absent from a daemon that
    /// doesn't say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runs_by_hand: Option<bool>,
}

fn is_zero_usize(value: &usize) -> bool {
    *value == 0
}

/// As [`Definition`] has them, by what a row knows of its triggers.
impl Summary {
    /// The app events that start it.
    fn app_events(&self) -> impl Iterator<Item = &When> {
        self.event
            .iter()
            .chain(&self.other_triggers)
            .filter(|when| when.scope().is_some())
    }

    fn starts_without_app_event(&self) -> bool {
        self.app_events().count() < self.trigger_count.max(1)
    }

    pub fn has_permission_prompt(&self) -> bool {
        self.app_events().any(When::answers_prompts)
    }

    pub fn has_steward(&self) -> bool {
        self.app_events().any(When::stewards)
    }

    pub fn answers_when_run(&self) -> bool {
        self.has_permission_prompt() && !self.starts_without_app_event()
    }

    pub fn answers_everywhere(&self) -> bool {
        !self.starts_without_app_event()
            && self
                .app_events()
                .all(|when| when.scope() == Some(PromptScope::Everywhere))
    }
}

impl Automation {
    pub fn summary(&self, last_state: Option<FiringState>) -> Summary {
        let redacted_when = self.definition.when.list_redacted();
        Summary {
            id: self.id,
            revision: self.revision,
            name: self.definition.name.clone(),
            provider: self.definition.agent.provider,
            directory: self.definition.agent.target.directory.clone(),
            enabled: self.enabled,
            next: self.next.clone(),
            active_firing: self.active_firing,
            last_state,
            waiting: None,
            blocked: self.blocked.clone(),
            paused_because: self.paused_because.clone(),
            failed_because: None,
            trigger_notes: self.trigger_notes.clone(),
            visibility: self.definition.visibility.unwrap_or_default(),
            event: redacted_when.is_event().then(|| redacted_when.clone()),
            other_triggers: self
                .definition
                .bot
                .extra_triggers
                .iter()
                .map(When::list_redacted)
                .collect(),
            builtin: self.definition.builtin.clone(),
            command: self.definition.command.as_ref().map(|command| command.id),
            pinned: self.definition.bot.pinned,
            project_agnostic: self.definition.bot.project_agnostic,
            trigger_label: Some(redacted_when.trigger_summary()),
            trigger_count: 1 + self.definition.bot.extra_triggers.len(),
            runs_by_hand: Some(self.definition.can_run_manually()),
            channel: self.channel,
            own_channel: self.channel.is_some()
                && self.channel != self.definition.agent.target.channel(),
            reuse_agent: self.reuse_agent,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryCursor {
    pub created_ms: u64,
    pub id: Uuid,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryPage {
    pub firings: Vec<Firing>,
    pub next: Option<HistoryCursor>,
}

#[cfg(test)]
#[path = "automations/history_wire_tests.rs"]
mod history_wire_tests;

mod visibility_wire;
pub use visibility_wire::{NEEDS_NEWER_FOR_CHANGE, NEEDS_NEWER_PEER};
