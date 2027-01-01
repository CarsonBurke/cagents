//! Saved command contracts shared by the daemon, CLI and windows.
//!
//! IPC uses postcard. Definitions, listed summaries and run requests each
//! carry a payload version. Freeze the fields inside each released version.
//! To grow one, keep its original layout as V1, add a new payload version, and
//! use the negotiated peer protocol to select a version the peer understands.
//! JSON uses named fields and defaults for new optional data. A command run
//! wraps the ordinary execution receipt to preserve its existing layout.

use std::{fmt, path::PathBuf, time::UNIX_EPOCH};

use serde::{Deserialize, Deserializer, Serialize, de};
use uuid::Uuid;

pub use crate::account::routing::{ScoredWindow, UsageGap};
use crate::{
    account::{
        AccountId,
        routing::{RoutingAlternative, RoutingBasis, RoutingEvaluation, RoutingRefusal},
    },
    agent::Provider,
    agent_execution::{self, Lineage},
    github_identity::GitHubRepoKey,
    model::{AgentId, RunId},
};

mod followers;
mod template;
pub use cagents_repository::commands::{Subject, SubjectContext, SubjectKind, UntrustedContext};
pub use followers::Followers;

pub const MAX_INPUT_BYTES: usize = 4 * 1024;
pub const MAX_PAGE: usize = 100;
pub const MAX_CAUSE_CHAIN: usize = 16;
/// Run history carries decisions inline, so bound each refusal trace.
pub const MAX_REFUSED_CANDIDATES: usize = 128;

/// Why a session can't run a command on an agent another computer already
/// runs: the command's prompt doesn't say who sent it.
pub const NOT_ON_A_DEVICES_AGENT: &str = "A session can't run a saved command on an existing agent of another computer, which would show it as the person's own words. Send the agent a prompt with `cagents agent send`, or run the command without `--agent`";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Request {
    List {
        after: Option<Uuid>,
        limit: u32,
    },
    Show {
        id: Uuid,
    },
    Create {
        request: Uuid,
        #[serde(with = "versioned")]
        definition: Definition,
    },
    Edit {
        request: Uuid,
        id: Uuid,
        revision: u64,
        #[serde(with = "versioned")]
        definition: Definition,
    },
    Remove {
        id: Uuid,
        revision: u64,
    },
    Run(#[serde(with = "versioned")] RunRequest),
    History {
        command: Uuid,
        before: Option<HistoryCursor>,
        limit: u32,
    },
    Proposals {
        after: Option<Uuid>,
        limit: u32,
    },
    Proposal {
        id: Uuid,
    },
    ResolveProposal {
        id: Uuid,
        revision: u64,
        approved: bool,
    },
    ShowRun {
        id: RunId,
    },
    ConfirmRun {
        id: RunId,
        approved: bool,
    },
    Find {
        name: String,
    },
    /// Read pending consent when a window opens or after reconnecting.
    PendingRunConfirmations {
        after: Option<RunId>,
        limit: u32,
    },
}

impl Request {
    /// Whether asking twice does no more than asking once.
    pub fn only_reads(&self) -> bool {
        matches!(
            self,
            Self::List { .. }
                | Self::Show { .. }
                | Self::History { .. }
                | Self::Proposals { .. }
                | Self::Proposal { .. }
                | Self::ShowRun { .. }
                | Self::Find { .. }
                | Self::PendingRunConfirmations { .. }
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Response {
    Listed(#[serde(with = "versioned")] Vec<Summary>),
    Command(Box<Command>),
    Removed,
    Run(Box<RunOutcome>),
    History(#[serde(serialize_with = "crate::agent::for_older::known_entries")] Vec<RunSummary>),
    Proposals(Vec<ProposalSummary>),
    Proposal(Box<Proposal>),
    RunStatus(Box<Run>),
    Refused(RunError),
    RunConfirmations(
        #[serde(serialize_with = "crate::agent::for_older::known_entries")] Vec<RunSummary>,
    ),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Command {
    pub id: Uuid,
    pub revision: u64,
    #[serde(with = "versioned")]
    pub definition: Definition,
    pub created_by: CreatedBy,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Summary {
    pub id: Uuid,
    pub revision: u64,
    pub name: String,
    pub description: String,
    pub accepts: Accepts,
    pub input_label: Option<String>,
    #[serde(serialize_with = "crate::agent::for_older::known_entries")]
    pub providers: Vec<Provider>,
    pub created_by: CreatedBy,
    /// Unix milliseconds when the current revision was published.
    pub updated_at: u64,
    /// Unix milliseconds when the most recent run was accepted.
    pub last_run_at: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Definition {
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub accepts: Accepts,
    pub prompt: String,
    #[serde(default)]
    pub input_label: Option<String>,
    pub variants: Vec<Variant>,
    #[serde(default)]
    pub accounts: Accounts,
    #[serde(default)]
    pub session: Session,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Accepts {
    Nothing,
    PullRequest,
    Issue,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Variant {
    pub provider: Provider,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub reasoning_effort: Option<String>,
    #[serde(default)]
    pub permission_mode: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Accounts {
    #[default]
    Auto,
    Pinned(Vec<AccountId>),
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Session {
    #[default]
    Foreground,
    Background,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CreatedBy {
    User,
    Agent { lineage: Lineage, name: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Change {
    Create,
    Edit { command: Uuid, revision: u64 },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Proposal {
    pub id: Uuid,
    pub revision: u64,
    pub owner: Lineage,
    pub change: Change,
    #[serde(with = "versioned")]
    pub requested: Definition,
    /// The definition with the proposer's permission ceiling applied.
    #[serde(with = "versioned")]
    pub definition: Definition,
    pub created_ms: u64,
    #[serde(with = "proposal_state_wire")]
    pub state: ProposalState,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProposalSummary {
    pub id: Uuid,
    pub revision: u64,
    pub owner: Lineage,
    pub change: Change,
    pub name: String,
    #[serde(with = "proposal_state_wire")]
    pub state: ProposalState,
}

pub use crate::proposals::ProposalState;

mod proposal_state_wire {
    use super::ProposalState;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use uuid::Uuid;

    #[derive(Serialize, Deserialize)]
    enum Wire {
        Pending,
        Approved { command: Uuid, revision: u64 },
        Rejected,
    }

    pub(super) fn serialize<S: Serializer>(
        value: &ProposalState,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        let wire = match *value {
            ProposalState::Pending => Wire::Pending,
            ProposalState::Approved { target, revision } => Wire::Approved {
                command: target,
                revision,
            },
            ProposalState::Declined => Wire::Rejected,
        };
        wire.serialize(serializer)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<ProposalState, D::Error> {
        Ok(match Wire::deserialize(deserializer)? {
            Wire::Pending => ProposalState::Pending,
            Wire::Approved { command, revision } => ProposalState::Approved {
                target: command,
                revision,
            },
            Wire::Rejected => ProposalState::Declined,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunRequest {
    pub command: Uuid,
    pub revision: u64,
    pub subject: Option<Subject>,
    pub input: Option<String>,
    /// Selected project or CLI working project. For a subject URL, a matching
    /// project takes precedence.
    pub project: Option<PathBuf>,
    pub agent: Option<AgentId>,
    pub idempotency_key: Uuid,
    /// An explicit account choice for this run, within the command's accounts.
    pub account: Option<AccountId>,
}

/// What a person typed to run a saved command that has not started, as their
/// window saves it. The daemon never sees it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnsentRun {
    /// The pull request or issue they entered, as they typed it.
    #[serde(default)]
    pub subject: Option<(SubjectKind, String)>,
    /// `subject` is a link they had open instead, kept until its project is.
    #[serde(default)]
    pub held: bool,
    #[serde(default)]
    pub input: String,
    /// The project it was typed in, which a bare number belongs to.
    #[serde(default)]
    pub project: Option<PathBuf>,
    /// The request last sent for it, when nobody has said whether it was
    /// taken: sent again unchanged, it runs at most once.
    #[serde(default)]
    pub unconfirmed: Option<RunRequest>,
}

/// What a person wrote in the form of a saved command and has not saved, as
/// their window saves it. The daemon never sees it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnsentCommand {
    /// The command it changes and the revision that was read; none for a new
    /// one.
    pub base: Option<(Uuid, u64)>,
    pub name: String,
    pub description: String,
    pub accepts: Accepts,
    /// Whether it asks for input, and what the input is called.
    pub asks: bool,
    pub input_label: String,
    pub prompt: String,
    pub agents: Vec<UnsentAgent>,
    /// Whether each run finds its account itself, rather than among `pinned`.
    pub automatic: bool,
    pub pinned: Vec<AccountId>,
    pub background: bool,
    /// The request that sends `attempted`, whose reply may have been lost:
    /// sent again unchanged, it is saved once.
    pub request: Uuid,
    #[serde(default)]
    pub attempted: Option<Definition>,
}

/// An agent chosen in a form, whether or not it could be started.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnsentAgent {
    pub provider: Provider,
    pub model: String,
    /// Whether the model is typed rather than chosen.
    pub custom_model: bool,
    pub effort: Option<String>,
    pub permission: String,
}

mod versioned {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    #[derive(Serialize, Deserialize)]
    enum Payload<T> {
        V1(T),
    }

    pub(super) fn serialize<T: Serialize, S: Serializer>(
        value: &T,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        if serializer.is_human_readable() {
            value.serialize(serializer)
        } else {
            Payload::V1(value).serialize(serializer)
        }
    }

    pub(super) fn deserialize<'de, T: Deserialize<'de>, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<T, D::Error> {
        if deserializer.is_human_readable() {
            T::deserialize(deserializer)
        } else {
            let Payload::V1(value) = Payload::deserialize(deserializer)?;
            Ok(value)
        }
    }
}

/// What started a command run. Nothing starts one from a hook yet, so `hook`
/// is always `None` and `cause_chain` always empty; they remain because saved
/// run records and the positional `History` response carry them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandRun {
    pub command: Uuid,
    pub revision: u64,
    pub hook: Option<HookId>,
    pub cause_chain: CauseChain,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct HookId(pub Uuid);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Cause {
    Hook(HookId),
    Run(RunId),
}

/// Ancestor IDs in execution order, bounded so a decoded chain cannot grow
/// without limit. Run and hook IDs never compare equal across kinds.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct CauseChain(Vec<Cause>);

impl CauseChain {
    pub fn as_slice(&self) -> &[Cause] {
        &self.0
    }

    pub fn push(&mut self, cause: Cause) -> Result<(), CauseChainFull> {
        if self.0.len() == MAX_CAUSE_CHAIN {
            return Err(CauseChainFull);
        }
        self.0.push(cause);
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("A command can have at most 16 causes")]
pub struct CauseChainFull;

impl<'de> Deserialize<'de> for CauseChain {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;

        impl<'de> de::Visitor<'de> for Visitor {
            type Value = CauseChain;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(formatter, "at most {MAX_CAUSE_CHAIN} command causes")
            }

            fn visit_seq<A: de::SeqAccess<'de>>(
                self,
                mut sequence: A,
            ) -> Result<Self::Value, A::Error> {
                let mut chain = CauseChain::default();
                while let Some(cause) = sequence.next_element()? {
                    chain.push(cause).map_err(de::Error::custom)?;
                }
                Ok(chain)
            }
        }

        deserializer.deserialize_seq(Visitor)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Run {
    pub summary: RunSummary,
    pub execution: agent_execution::Run,
}

/// Why an accepted saved-command run has not started yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunWait {
    /// Every agent slot is taken; it starts once one is free.
    Slot,
    /// Its agent is already at work; it starts once that turn ends.
    Agent,
    /// A wait reason a newer daemon names.
    #[serde(other)]
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(remote = "Self")]
pub struct RunSummary {
    pub id: RunId,
    pub agent: AgentId,
    pub provenance: CommandRun,
    pub origin: agent_execution::Origin,
    pub subject: Option<Subject>,
    pub input: Option<String>,
    pub project: PathBuf,
    pub session: Session,
    #[serde(serialize_with = "crate::agent::absent_where_unknown")]
    pub routing: Option<RoutingDecision>,
    pub accepted_ms: u64,
    pub state: agent_execution::State,
    /// Why an accepted run has not started yet. Carried in JSON (such as
    /// [`crate::terminal_ipc::named::CommandJson`]); omitted in the positional
    /// postcard layout older peers read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waits: Option<RunWait>,
    /// When [`Self::waits`] is [`Some(RunWait::Slot)`], what holds the agent
    /// slots right now. Carried in JSON only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slots: Option<agent_execution::concurrency::SlotOccupancy>,
    /// What is said of the run's model or effort where the account it went to
    /// didn't list that. Carried in JSON only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unlisted: Option<String>,
}

/// The layout the numbered protocol recorded. Postcard is positional, so
/// fields added since travel only as JSON (such as
/// [`crate::terminal_ipc::named::CommandJson`]).
#[derive(Serialize, Deserialize)]
#[serde(remote = "RunSummary", rename = "RunSummary")]
struct BaselineRunSummary {
    id: RunId,
    agent: AgentId,
    provenance: CommandRun,
    origin: agent_execution::Origin,
    subject: Option<Subject>,
    input: Option<String>,
    project: PathBuf,
    session: Session,
    #[serde(serialize_with = "crate::agent::absent_where_unknown")]
    routing: Option<RoutingDecision>,
    accepted_ms: u64,
    state: agent_execution::State,
    #[serde(skip)]
    waits: Option<RunWait>,
    #[serde(skip)]
    slots: Option<agent_execution::concurrency::SlotOccupancy>,
    #[serde(skip)]
    unlisted: Option<String>,
}

impl Serialize for RunSummary {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if serializer.is_human_readable() {
            RunSummary::serialize(self, serializer)
        } else {
            BaselineRunSummary::serialize(self, serializer)
        }
    }
}

impl<'de> Deserialize<'de> for RunSummary {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        if deserializer.is_human_readable() {
            RunSummary::deserialize(deserializer)
        } else {
            BaselineRunSummary::deserialize(deserializer)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryCursor {
    pub accepted_ms: u64,
    pub run: RunId,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RunOutcome {
    Started(RunSummary),
    AlreadyRunning(RunSummary),
    Replayed(RunSummary),
    /// A foreground request accepted without an open app window.
    ContinuedInBackground(RunSummary),
    AwaitingConfirmation(RunSummary),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[serde(remote = "Self")]
pub enum RunError {
    #[error("Commands are not yet supported")]
    Unsupported,
    #[error("{0}")]
    InvalidRequest(String),
    #[error("This command was removed")]
    CommandUnavailable { command: Uuid },
    #[error("The command changed since it was listed (current revision {current_revision})")]
    CommandChanged { current_revision: u64 },
    #[error("Open a project for {}", repository.gh_selector())]
    UnknownRepository { repository: GitHubRepoKey },
    #[error("Choose a project for {}", repository.gh_selector())]
    AmbiguousRepository {
        repository: GitHubRepoKey,
        projects: Vec<PathBuf>,
    },
    #[error("Project {} is closed", crate::workspace_model::primary_checkout(project).display())]
    ProjectClosed { project: PathBuf },
    #[error("Select a project to run this command")]
    NoFocusedProject,
    #[error("No eligible account{}", reset_notice(earliest.as_ref()))]
    NoEligibleAccount {
        #[serde(serialize_with = "crate::agent::absent_where_unknown")]
        earliest: Option<AccountReset>,
    },
    #[error("Sign in to {} to run this command", provider.label())]
    LoginNeeded {
        provider: Provider,
        account: Option<AccountId>,
    },
    #[error("{} does not offer the model {model}", provider.label())]
    ModelNotOffered { provider: Provider, model: String },
    #[error("Could not read GitHub context: {0}")]
    ContextUnavailable(String),
    #[error("{0}")]
    PermissionDenied(String),
    #[error("This request ID was already used for different work")]
    IdempotencyConflict,
    #[error("{0}")]
    Unavailable(String),
    #[error("A command named {name:?} already exists")]
    CommandNameTaken { name: String },
    /// The run's record is missing or can't be read, and asking again won't
    /// change that. Carried in JSON only (such as
    /// [`crate::terminal_ipc::named::CommandJson`]): the numbered protocol
    /// recorded its variants without it, so there it is [`Self::Unavailable`].
    #[error("{0}")]
    #[serde(skip_deserializing)]
    RunUnreadable(String),
}

impl Serialize for RunError {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::RunUnreadable(reason) if !serializer.is_human_readable() => {
                RunError::serialize(&Self::Unavailable(reason.clone()), serializer)
            }
            error => RunError::serialize(error, serializer),
        }
    }
}

impl<'de> Deserialize<'de> for RunError {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        enum Json {
            RunUnreadable(String),
            #[serde(untagged)]
            Recorded(#[serde(deserialize_with = "RunError::deserialize")] RunError),
        }

        if !deserializer.is_human_readable() {
            return RunError::deserialize(deserializer);
        }
        Ok(match Json::deserialize(deserializer)? {
            Json::RunUnreadable(reason) => Self::RunUnreadable(reason),
            Json::Recorded(error) => error,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountReset {
    pub provider: Provider,
    pub account: AccountId,
    pub reset_ms: u64,
}

fn reset_notice(earliest: Option<&AccountReset>) -> String {
    let Some(reset) = earliest else {
        return String::new();
    };
    let now_ms = UNIX_EPOCH.elapsed().unwrap_or_default().as_millis();
    let remaining_ms = u128::from(reset.reset_ms).saturating_sub(now_ms);
    if remaining_ms == 0 {
        return format!(". The earliest {} reset has passed", reset.provider.label());
    }
    let minutes = remaining_ms.div_ceil(60_000);
    format!(
        ". The earliest {} account resets in {minutes} min",
        reset.provider.label()
    )
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoutingDecision {
    pub provider: Provider,
    pub account: AccountId,
    pub model: Option<String>,
    pub reason: RoutingReason,
    pub effort: Option<String>,
    /// Index in the command revision's provider variants, starting at zero.
    #[serde(default)]
    pub variant_index: u32,
    pub window: Option<ScoredWindow>,
    #[serde(default, serialize_with = "crate::agent::for_older::known_entries")]
    pub refused: Vec<RefusedCandidate>,
}

impl RoutingDecision {
    /// Capture the winning route and its evidence at the time of evaluation.
    pub fn from_evaluation(evaluation: &RoutingEvaluation) -> Option<Self> {
        let chosen = evaluation.chosen()?;
        let (window, reason) = match chosen.outcome.as_ref().ok()? {
            RoutingBasis::Capacity(score) => (Some(score.window), RoutingReason::capacity(score)),
            RoutingBasis::Unmeasured(gap) => (None, RoutingReason::MissingUsage { gap: *gap }),
        };
        let refused = evaluation
            .alternatives()
            .filter_map(|(candidate, alternative)| {
                let RoutingAlternative::Refused(refusal) = alternative else {
                    return None;
                };
                Some(RefusedCandidate {
                    provider: candidate.provider,
                    account: Some(candidate.account.clone()),
                    variant_index: candidate.variant_index,
                    reason: refusal.into(),
                })
            })
            .take(MAX_REFUSED_CANDIDATES)
            .collect();
        Some(Self {
            provider: chosen.provider,
            account: chosen.account.clone(),
            model: chosen.model.clone(),
            reason,
            effort: chosen.effort.clone(),
            variant_index: chosen.variant_index,
            window,
            refused,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefusedCandidate {
    pub provider: Provider,
    pub account: Option<AccountId>,
    pub variant_index: u32,
    pub reason: RefusalReason,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RefusalReason {
    LoginNeeded,
    Limited {
        reset_ms: Option<u64>,
    },
    ModelNotOffered,
    PermissionDenied,
    AccountUnavailable,
    LowAllowance {
        window: ScoredWindow,
        /// Allowance the provider reported left: none.
        remaining_basis_points: u16,
        /// Unix milliseconds when all known low allowances have reset.
        reset_ms: Option<u64>,
    },
    Disabled,
    UsageUnconfirmed {
        gap: UsageGap,
    },
    OutsidePinnedSet,
}

impl From<&RoutingRefusal> for RefusalReason {
    fn from(refusal: &RoutingRefusal) -> Self {
        match *refusal {
            RoutingRefusal::LoginNeeded => Self::LoginNeeded,
            RoutingRefusal::Limited { reset_ms } => Self::Limited { reset_ms },
            RoutingRefusal::ModelNotOffered => Self::ModelNotOffered,
            RoutingRefusal::PermissionDenied => Self::PermissionDenied,
            RoutingRefusal::AccountUnavailable => Self::AccountUnavailable,
            RoutingRefusal::LowAllowance {
                window,
                remaining_basis_points,
                reset_ms,
                ..
            } => Self::LowAllowance {
                window,
                remaining_basis_points,
                reset_ms,
            },
            RoutingRefusal::Disabled => Self::Disabled,
            RoutingRefusal::UsageUnconfirmed { gap } => Self::UsageUnconfirmed { gap },
            RoutingRefusal::OutsidePinnedSet => Self::OutsidePinnedSet,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RoutingReason {
    SelectedAccount,
    PaceSurplus {
        /// Provider-reported allowance before the in-flight debit.
        remaining_basis_points: u16,
        /// Fraction of the window's time remaining, in basis points.
        window_remaining_basis_points: u16,
        in_flight_debit_basis_points: u16,
        /// Absolute reset time in Unix milliseconds.
        reset_ms: Option<u64>,
    },
    MissingUsage {
        gap: UsageGap,
    },
    UserOverride,
    /// Placed by capacity: whether the account can sustain its work and
    /// this run until its reset, and how much allowance the run uses that
    /// would otherwise go unused.
    Capacity {
        /// Provider-reported allowance in the budget window.
        remaining_basis_points: u16,
        /// Expected to be spent by work already on the account before its
        /// reset.
        committed_basis_points: u16,
        /// Probability of running out of `risk_window` before its reset.
        risk_basis_points: u16,
        /// The allowance most at risk.
        risk_window: ScoredWindow,
        /// Whether that risk was acceptable; if not, every account was
        /// risky and this one stalls the least work.
        safe: bool,
        /// Absolute reset time in Unix milliseconds.
        reset_ms: Option<u64>,
    },
}

impl RoutingReason {
    pub fn capacity(score: &crate::account::routing::CapacityScore) -> Self {
        Self::Capacity {
            remaining_basis_points: score.remaining_basis_points,
            committed_basis_points: score.committed_basis_points,
            risk_basis_points: score.risk_basis_points,
            risk_window: score.risk_window,
            safe: score.safe(),
            reset_ms: score.reset_ms,
        }
    }

    /// How the run's account was chosen, in a reader's words.
    pub fn describe(&self) -> String {
        match self {
            Self::SelectedAccount => "the account new chats in this project use".into(),
            Self::PaceSurplus {
                remaining_basis_points,
                window_remaining_basis_points,
                ..
            } => format!(
                "most usage to spare: {}% left with {}% of its window to go",
                remaining_basis_points / 100,
                window_remaining_basis_points / 100
            ),
            Self::MissingUsage { .. } => "no usage reported yet to compare".into(),
            Self::UserOverride => "chosen for this run".into(),
            Self::Capacity {
                remaining_basis_points,
                committed_basis_points,
                risk_basis_points,
                risk_window,
                safe,
                ..
            } => {
                let percent = |basis_points: &u16| (basis_points + 50) / 100;
                let mut reason = if *safe {
                    format!(
                        "most of its usage limit likely to go unused: {}% left",
                        percent(remaining_basis_points)
                    )
                } else {
                    format!(
                        "every account may run out; this one stalls the least work: {}% left",
                        percent(remaining_basis_points)
                    )
                };
                if *committed_basis_points >= 50 {
                    reason.push_str(&format!(
                        ", about {}% expected for work in progress",
                        percent(committed_basis_points)
                    ));
                }
                if !*safe {
                    reason.push_str(&format!(
                        ", {}% likely to run out before {} resets",
                        percent(risk_basis_points),
                        risk_window.allowance()
                    ));
                }
                reason
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cause_chain_is_typed_and_bounded_on_the_wire() {
        let id = Uuid::new_v4();
        let hook = Cause::Hook(HookId(id));
        let run = Cause::Run(RunId::from(id));
        assert_ne!(hook, run);
        let mut chain = CauseChain::default();
        for _ in 0..MAX_CAUSE_CHAIN {
            chain.push(hook).unwrap();
        }
        assert_eq!(chain.push(run), Err(CauseChainFull));

        let bytes = postcard::to_stdvec(&chain).unwrap();
        assert_eq!(postcard::from_bytes::<CauseChain>(&bytes).unwrap(), chain);
        let too_long = vec![hook; MAX_CAUSE_CHAIN + 1];
        let bytes = postcard::to_stdvec(&too_long).unwrap();
        assert!(postcard::from_bytes::<CauseChain>(&bytes).is_err());
        let too_long = serde_json::to_vec(&too_long).unwrap();
        assert!(serde_json::from_slice::<CauseChain>(&too_long).is_err());
    }

    #[test]
    fn a_closed_project_is_named_by_its_folder() {
        let closed = |project: &str| {
            RunError::ProjectClosed {
                project: project.into(),
            }
            .to_string()
        };
        assert_eq!(closed("/work/app/.git"), "Project /work/app is closed");
        assert_eq!(closed("/work/notes"), "Project /work/notes is closed");
    }

    #[test]
    fn a_removed_command_error_uses_a_label_without_its_id() {
        let error = RunError::CommandUnavailable {
            command: Uuid::new_v4(),
        };
        assert_eq!(error.to_string(), "This command was removed");
    }

    #[test]
    fn an_unreadable_run_is_unavailable_to_a_reader_of_the_numbered_protocol() {
        let reason = || "This run's record is missing".to_owned();
        let refused = Response::Refused(RunError::RunUnreadable(reason()));
        let json = serde_json::to_string(&refused).unwrap();
        assert_eq!(serde_json::from_str::<Response>(&json).unwrap(), refused);

        let older = Response::Refused(RunError::Unavailable(reason()));
        let bytes = postcard::to_stdvec(&refused).unwrap();
        assert_eq!(bytes, postcard::to_stdvec(&older).unwrap());
        assert_eq!(postcard::from_bytes::<Response>(&bytes).unwrap(), older);

        // The recorded variants read as they did, whatever their kind.
        for error in [
            RunError::Unsupported,
            RunError::Unavailable(reason()),
            RunError::CommandChanged {
                current_revision: 3,
            },
        ] {
            let json = serde_json::to_string(&error).unwrap();
            assert_eq!(serde_json::from_str::<RunError>(&json).unwrap(), error);
            let bytes = postcard::to_stdvec(&error).unwrap();
            assert_eq!(postcard::from_bytes::<RunError>(&bytes).unwrap(), error);
        }
    }

    #[test]
    fn run_summary_carries_wait_reason_and_slots_in_json_only() {
        let occupancy = agent_execution::concurrency::SlotOccupancy {
            running: 4,
            limit: 4,
            interrupted: 3,
            your_interrupted: 1,
        };
        let summary = RunSummary {
            id: RunId::from(Uuid::from_u128(1)),
            agent: AgentId::from(Uuid::from_u128(2)),
            provenance: CommandRun {
                command: Uuid::from_u128(3),
                revision: 1,
                hook: None,
                cause_chain: Default::default(),
            },
            origin: agent_execution::Origin::User,
            subject: None,
            input: None,
            project: PathBuf::from("/work/app"),
            session: Session::Foreground,
            routing: None,
            accepted_ms: 42,
            state: agent_execution::State::Accepted,
            waits: Some(RunWait::Slot),
            slots: Some(occupancy),
            unlisted: Some("Codex doesn't list high effort.".into()),
        };
        let json = serde_json::to_string(&summary).unwrap();
        assert_eq!(serde_json::from_str::<RunSummary>(&json).unwrap(), summary);

        // Older JSON without these deserializes cleanly.
        let mut legacy: serde_json::Value = serde_json::from_str(&json).unwrap();
        legacy.as_object_mut().unwrap().remove("waits");
        legacy.as_object_mut().unwrap().remove("slots");
        legacy.as_object_mut().unwrap().remove("unlisted");
        let parsed: RunSummary = serde_json::from_value(legacy).unwrap();
        assert_eq!(parsed.waits, None);
        assert_eq!(parsed.slots, None);
        assert_eq!(parsed.unlisted, None);

        // Unknown wait reasons from a newer daemon decode as `RunWait::Other`.
        let mut future: serde_json::Value = serde_json::from_str(&json).unwrap();
        future["waits"] = serde_json::json!("update");
        let parsed: RunSummary = serde_json::from_value(future).unwrap();
        assert_eq!(parsed.waits, Some(RunWait::Other));

        // Postcard keeps the 11-field baseline layout.
        let bytes = postcard::to_stdvec(&summary).unwrap();
        let decoded: RunSummary = postcard::from_bytes(&bytes).unwrap();
        assert_eq!(decoded.waits, None);
        assert_eq!(decoded.slots, None);
        assert_eq!(decoded.unlisted, None);
        assert_eq!(decoded.id, summary.id);
        assert_eq!(decoded.state, summary.state);
    }
}
