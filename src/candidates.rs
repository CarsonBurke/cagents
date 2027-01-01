//! Wire types for daemon-owned candidates. Reads never start an agent.

pub mod items;
pub mod steward;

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

/// Why a dismissal leaves a worktree: the candidates titled `open` were filed
/// from it.
pub fn keeping(open: &[String]) -> Option<String> {
    still_open(open, "Dismiss it first.", "Dismiss them first.")
}

/// What someone who deletes a worktree should know: the candidates titled
/// `open` were filed from it.
pub fn losing_checkout(open: &[String]) -> Option<String> {
    still_open(
        open,
        "Once the worktree is gone, its page can't open a pull request.",
        "Once the worktree is gone, their pages can't open pull requests.",
    )
}

fn still_open(open: &[String], one: &str, several: &str) -> Option<String> {
    let (first, more) = open.split_first()?;
    Some(if more.is_empty() {
        format!("The candidate “{first}” is still open in this worktree. {one}")
    } else {
        format!(
            "The candidate “{first}” and {} more are still open in this worktree. {several}",
            more.len()
        )
    })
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
    /// Queued for an agent to steward, which nothing does any more. A store
    /// opens such a candidate again, so only an older daemon still says this.
    Queued {
        mode: StewardMode,
        attempt: Uuid,
    },
    Promoted {
        pull_request: String,
    },
    Discarded,
}

/// What a candidate was queued for before the steward queue was removed. Its
/// history still says so.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum StewardMode {
    Soft,
    Merge,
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

/// What a person wrote on a candidate and has not sent, as their window saves
/// it. The daemon never sees it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnsentFeedback {
    pub comment: String,
    /// Who it goes to, once the person chose.
    #[serde(default)]
    pub destination: Option<FeedbackDestination>,
    #[serde(default)]
    pub review: Vec<InlineComment>,
    #[serde(default)]
    pub unconfirmed: Option<UnconfirmedFeedback>,
}

/// Feedback that was sent and that nobody has said arrived. Sent again under
/// the same ID, the daemon takes it once.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnconfirmedFeedback {
    pub id: Uuid,
    pub feedback: Feedback,
    pub destination: FeedbackDestination,
    /// Why it failed, or nothing while its answer was still to come.
    #[serde(default)]
    pub failure: Option<String>,
}

/// A comment a person sent the agent that made a pull request, as their
/// window saves it until they know what came of it. The daemon never sees it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SentComment {
    pub id: Uuid,
    /// The pull request's address.
    pub pull_request: String,
    pub text: String,
    pub outcome: CommentOutcome,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CommentOutcome {
    /// Its answer is still to come.
    Sending,
    /// It didn't arrive, for this reason, and can be sent again.
    NotSent(String),
    /// It may have arrived: its answer was lost, for this reason. Only the
    /// person can say whether to send it again.
    Unsure(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum FeedbackDelivery {
    Pending,
    /// Durable acknowledgement that the message was posted. Read replies
    /// project the mailbox's current state when its store is available.
    Sent {
        message: MessageId,
    },
    /// Accepted for a new agent, which has no session until it starts. Read
    /// replies say what has become of it since.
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
    #[serde(serialize_with = "crate::agent::absent_where_unknown")]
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
    #[serde(serialize_with = "crate::agent::for_older::known_entries")]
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
    /// Retired with the steward queue and refused with
    /// [`crate::terminal_ipc::RETIRED_STEWARD_QUEUE`], as is the next. They hold
    /// their positions so later requests keep their tags.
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

impl Request {
    /// Whether asking twice does no more than asking once.
    pub fn only_reads(&self) -> bool {
        matches!(
            self,
            Self::List { .. } | Self::Show { .. } | Self::Timeline { .. } | Self::ByChannel { .. }
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Response {
    Candidate(Box<Candidate>),
    List(ListPage),
    Timeline(TimelinePage),
    Feedback(FeedbackReceipt),
    ByChannel(Option<Box<Candidate>>),
}
