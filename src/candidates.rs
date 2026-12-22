//! Wire types for daemon-owned candidates. Reads never start an agent.

pub mod items;
pub mod quoted;

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    account::AccountId,
    agent::Provider,
    agent_execution::{Lineage, mailbox},
    model::{AgentId, ChannelId, MessageId, TerminalId},
};

pub type CandidateId = Uuid;
pub const DEFAULT_LIMIT: u16 = 20;
pub const MAX_LIMIT: u16 = 50;
pub const MAX_TEXT_BYTES: usize = 32 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Candidate {
    pub id: CandidateId,
    pub title: String,
    pub description: String,
    pub project: PathBuf,
    pub worktree: PathBuf,
    pub branch: String,
    pub base_branch: String,
    pub author: Option<Author>,
    pub created_ms: u64,
    pub updated_ms: u64,
    pub state: State,
    pub channel: Option<ChannelId>,
    pub last_viewed_ms: Option<u64>,
    /// Projected at read time. A removed checkout does not remove its candidate.
    pub worktree_gone: bool,
    pub session_ended: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Author {
    pub session: TerminalId,
    pub lineage: Lineage,
    /// The authoring session's channel when it filed the candidate.
    pub channel: Option<ChannelId>,
    /// Stable provider item ID as returned by the transcript API, when available.
    pub transcript_item: Option<String>,
    /// Captured when the candidate is filed. The legacy wire and record layouts
    /// omit this value; the named list reply carries it separately.
    #[serde(skip)]
    pub identity: Option<AuthorIdentity>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum State {
    Open,
    Queued { mode: StewardMode, attempt: Uuid },
    Promoted { pull_request: String },
    Discarded,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum StewardMode {
    Soft,
    Merge,
}

impl StewardMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Soft => "soft",
            Self::Merge => "merge",
        }
    }

    pub fn from_str_name(value: &str) -> Option<Self> {
        match value {
            "soft" => Some(Self::Soft),
            "merge" => Some(Self::Merge),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Soft => "Soft",
            Self::Merge => "Merge",
        }
    }
}

/// Durable lifecycle state of one stewarding attempt in `candidate_steward_attempts`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StewardStatus {
    /// Queued without a bound automation (e.g. legacy backlog); requires explicit
    /// user approval (`StewardRequest::ApplyToBacklog`) before the daemon claims it.
    PendingBacklog,
    /// Bound to an automation revision and waiting its turn in FIFO queue order.
    Queued,
    /// The daemon is claiming or reconciling a firing in the workspace registry.
    Claiming,
    /// Linked to an active automation firing/run.
    Running,
    /// Stopped because a pre-dispatch recheck or post-turn verification requires
    /// a person's decision (surfaced in Attention).
    NeedsDecision,
    /// Verified outcome completed cleanly.
    Succeeded,
    /// Execution failed without recovery; the person can retry as a new attempt.
    Failed,
    /// Cancelled by the person; any late result for this attempt is fenced out.
    Cancelled,
}

impl StewardStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PendingBacklog => "pending_backlog",
            Self::Queued => "queued",
            Self::Claiming => "claiming",
            Self::Running => "running",
            Self::NeedsDecision => "needs_decision",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn from_str_name(value: &str) -> Option<Self> {
        match value {
            "pending_backlog" => Some(Self::PendingBacklog),
            "queued" => Some(Self::Queued),
            "claiming" => Some(Self::Claiming),
            "running" => Some(Self::Running),
            "needs_decision" => Some(Self::NeedsDecision),
            "succeeded" => Some(Self::Succeeded),
            "failed" => Some(Self::Failed),
            "cancelled" => Some(Self::Cancelled),
            _ => None,
        }
    }

    pub fn is_active(self) -> bool {
        matches!(self, Self::Queued | Self::Claiming | Self::Running)
    }

    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Succeeded | Self::Failed | Self::Cancelled)
    }
}

/// Structured reason an attempt requires a person's decision rather than
/// continuing automatically.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StewardDecisionReason {
    CheckoutReplaced,
    CheckoutMissing,
    BranchChanged,
    HeadMoved,
    WorkChangedDuringStewardship,
    DirtyWorktree,
    NotMergedIntoBase,
    AutomationChanged,
    AutomationDisabled,
    AutomationBlocked,
    AutomationRemoved,
    RunFailed,
    RunCancelled,
    RunInterrupted,
    ReceiptRetired,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StewardDecision {
    pub reason: StewardDecisionReason,
    pub detail: String,
    pub observed_commit: Option<String>,
}

/// Supporting Git and run evidence recorded for a steward attempt outcome.
/// A completed agent turn alone never proves a merge; these fields capture what
/// the daemon independently verified in Git and the automation registry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StewardEvidence {
    pub starting_commit: String,
    pub resulting_commit: Option<String>,
    pub commits_added: u64,
    pub diff_stat: Option<DiffStat>,
    pub dirty_tree: bool,
    pub merged_into_base: bool,
    pub verified_commit: Option<String>,
    pub firing_id: Option<Uuid>,
    pub agent_id: Option<AgentId>,
    pub run_id: Option<Uuid>,
    pub summary: Option<String>,
}

/// One durable stewarding attempt stored alongside its `StewardingQueued` event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StewardAttempt {
    /// Equals `events.sequence` of the `StewardingQueued` event inserted in the
    /// same transaction, defining strict FIFO order across restarts.
    pub queue_order: i64,
    pub attempt: Uuid,
    pub candidate: CandidateId,
    pub mode: StewardMode,
    pub automation: Option<Uuid>,
    pub automation_revision: Option<u64>,
    pub checkout_path: PathBuf,
    pub checkout_identity: Option<crate::automations::DirectoryIdentity>,
    pub branch: String,
    pub base_branch: String,
    pub reviewed_commit: String,
    pub reviewed_base: String,
    pub status: StewardStatus,
    pub firing_id: Option<Uuid>,
    pub agent_id: Option<AgentId>,
    pub run_id: Option<Uuid>,
    pub decision: Option<StewardDecision>,
    pub evidence: Option<StewardEvidence>,
    pub created_ms: u64,
    pub updated_ms: u64,
}

/// Why a queued steward attempt is currently waiting or stopped.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StewardWaitReason {
    Running,
    AheadInQueue { position: usize },
    AutomationBusy,
    AutomationDisabled,
    AutomationBlocked,
    NeedsBacklogConsent,
    NeedsDecision,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StewardQueueItem {
    pub attempt: StewardAttempt,
    pub candidate_title: String,
    pub automation_name: Option<String>,
    pub wait_reason: Option<StewardWaitReason>,
}

/// Requests sent over the capability-gated `candidate.steward.v1` JSON RPC.
/// All mutations require user authority (`actor.require_user()`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StewardRequest {
    Queue {
        candidate: CandidateId,
        mode: StewardMode,
        attempt: Uuid,
        automation: Uuid,
    },
    Cancel {
        candidate: CandidateId,
        attempt: Uuid,
    },
    Retry {
        candidate: CandidateId,
        previous_attempt: Uuid,
        new_attempt: Uuid,
        automation: Option<Uuid>,
    },
    ApplyToBacklog {
        automation: Uuid,
        candidates: Vec<CandidateId>,
    },
    Status {
        project: Option<PathBuf>,
    },
    History {
        candidate: CandidateId,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StewardResponse {
    Attempt(Box<StewardAttempt>),
    Applied(Vec<StewardAttempt>),
    Status(Vec<StewardQueueItem>),
    History(Vec<StewardAttempt>),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InlineComment {
    /// Repository-relative path as it was at the anchor commit.
    pub file: PathBuf,
    /// One-based file line.
    pub line: u32,
    /// Full Git commit object ID.
    pub commit: String,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Feedback {
    Comment(String),
    Review(Vec<InlineComment>),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum FeedbackDestination {
    Author,
    NewSession {
        provider: Option<Provider>,
        account: Option<AccountId>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum FeedbackDelivery {
    Pending,
    /// Durable acknowledgement that the message was posted. Read replies
    /// project the mailbox's current state when its store is available.
    Sent {
        message: MessageId,
    },
    Started {
        agent: AgentId,
        session: Option<TerminalId>,
    },
    Failed(String),
    FailedToStart {
        agent: AgentId,
        reason: String,
    },
    /// A read-time projection. An absent state means the mailbox no longer
    /// has this message, and the same feedback ID can be sent again.
    AuthorMailbox {
        message: MessageId,
        state: Option<mailbox::State>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SessionStatus {
    Pending,
    Running,
    Ended,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Event {
    pub sequence: i64,
    pub at_ms: u64,
    pub kind: EventKind,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum EventKind {
    Created,
    Edited,
    StateChanged(State),
    Commit {
        oid: String,
    },
    Comment {
        session: Option<TerminalId>,
        text: String,
    },
    Feedback {
        id: Uuid,
        feedback: Feedback,
        destination: FeedbackDestination,
        delivery: FeedbackDelivery,
    },
    SessionLinked {
        agent: Option<AgentId>,
        session: Option<TerminalId>,
        status: SessionStatus,
    },
    StewardingQueued {
        mode: StewardMode,
        attempt: Uuid,
    },
    StewardingFinished {
        attempt: Uuid,
        detail: Option<String>,
    },
    PullRequestOpened {
        url: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListPage {
    /// Newest-created first. Order stays fixed when a candidate is edited.
    pub candidates: Vec<Candidate>,
    pub earlier: Option<i64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListFilter {
    pub project: Option<PathBuf>,
    pub state: Option<ListState>,
    /// Matches a recorded promotion or a pull request known for the checkout.
    pub has_pull_request: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ListState {
    /// All candidates still under consideration, including queued candidates.
    Active,
    Closed,
    Open,
    Queued,
    Promoted,
    Discarded,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListRowsPage {
    /// Newest-filed first, with a cursor independent of edits.
    pub rows: Vec<ListRow>,
    pub earlier: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListRow {
    pub candidate: Candidate,
    pub author_identity: Option<AuthorIdentity>,
    pub diff_stat: Option<DiffStat>,
    pub activity: Option<Activity>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffStat {
    pub files: u64,
    pub additions: u64,
    pub deletions: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthorIdentity {
    pub title: Option<String>,
    pub provider: Option<Provider>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Activity {
    Working,
    Waiting,
}

/// Compare the whole token. A daemon reopening its store starts a new epoch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Revision {
    pub epoch: Uuid,
    pub sequence: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimelinePage {
    /// Oldest first within the page. Fetch the previous page using `earlier`.
    pub events: Vec<Event>,
    pub earlier: Option<i64>,
    /// The latest-page snapshot covered by this read. Use with MarkViewed.
    pub through_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeedbackReceipt {
    pub event: Event,
    pub delivery: FeedbackDelivery,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Request {
    Create {
        /// Client-generated identity. A retry with the original content is safe.
        id: CandidateId,
        title: String,
        description: String,
        directory: Option<PathBuf>,
        base_branch: Option<String>,
    },
    Update {
        id: CandidateId,
        title: Option<String>,
        description: Option<String>,
    },
    List {
        project: Option<PathBuf>,
        before: Option<i64>,
        limit: u16,
    },
    Show {
        id: CandidateId,
    },
    Timeline {
        id: CandidateId,
        before: Option<i64>,
        limit: u16,
    },
    Comment {
        id: CandidateId,
        text: String,
    },
    Discard {
        id: CandidateId,
    },
    Promote {
        id: CandidateId,
        pull_request: String,
    },
    Feedback {
        id: CandidateId,
        feedback_id: Uuid,
        feedback: Feedback,
        destination: FeedbackDestination,
    },
    /// Reverse lookup for an existing candidate channel.
    ByChannel {
        channel: ChannelId,
    },
    MarkViewed {
        id: CandidateId,
        /// The update time the client actually displayed.
        through_ms: u64,
    },
    Queue {
        id: CandidateId,
        mode: StewardMode,
        attempt: Uuid,
    },
    FinishStewarding {
        id: CandidateId,
        attempt: Uuid,
        detail: Option<String>,
        pull_request: Option<String>,
    },
    /// Open or create the candidate's channel without starting a session.
    EnsureChannel {
        id: CandidateId,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Response {
    Candidate(Box<Candidate>),
    List(ListPage),
    Timeline(TimelinePage),
    Feedback(FeedbackReceipt),
    ByChannel(Option<Box<Candidate>>),
}
