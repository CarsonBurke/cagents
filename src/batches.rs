//! Issues and pull requests a person handed over together, worked on until
//! each is finished or needs them.
//!
//! A batch is an ordered list of [requests](crate::requests) with a number of
//! places. The daemon starts their agents, tells one that rests with its work
//! unfinished how things stand, and gives up to the person after
//! [`FOLLOW_UPS`]. [`plan`] decides all of that, from facts alone: it takes no
//! agent's word for anything, and what isn't known decides nothing. It never
//! merges anything itself.
//!
//! What is here travels as JSON in named operations and is stored as it
//! travels, so a field added here needs a default.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    agent_execution::Spec,
    model::{MessageId, TerminalId},
    requests::{Goal, Request as Asked, RequestId, Start as Started, Subject},
    work::{
        PullRequestState,
        holders::SendBack,
        next_step::{Going, Need, NextStep},
    },
};

pub type BatchId = Uuid;

/// How many items a batch works on at a time unless the person says.
pub const DEFAULT_AT_A_TIME: u16 = 3;
pub const MAX_AT_A_TIME: u16 = 32;
pub const MAX_ITEMS: usize = 200;
/// How long the person's words may be, so that a follow-up, which repeats
/// them, still fits in a message.
pub const MAX_WORDS_BYTES: usize = 48 * 1024;
/// How many follow-ups an item's agent gets from its batch.
pub const FOLLOW_UPS: usize = 3;
/// After how many items in a row that came to nothing a batch pauses.
pub const FRUITLESS_IN_A_ROW: u8 = 3;
/// How many questions to the person may wait before nothing new starts.
pub const QUESTIONS: usize = 6;
/// How long an agent has to have been at rest before anything is made of it.
pub const QUIET_MS: u64 = 30_000;
/// How long what GitHub said is acted on.
pub const FRESH_FOR_MS: u64 = 10 * 60 * 1_000;
/// How long an item may wait for the same thing, other than usage, before the
/// person is told.
pub const WAITS_AT_MOST_MS: u64 = 24 * 60 * 60 * 1_000;
/// How many checks a follow-up names.
const NAMED: usize = 5;

/// A request of `batch.v1`. Only the person makes one that changes something;
/// an agent may list and show.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Request {
    /// Answered once the batch is saved, before any agent starts. A refusal
    /// saves nothing. Repeating a saved batch's request returns that batch.
    Start(Box<Start>),
    /// Every batch the daemon still has, newest first.
    List,
    Show {
        id: BatchId,
    },
    /// Starts and sends nothing more. Its agents go on unless `interrupt`.
    Stop {
        id: BatchId,
        interrupt: bool,
    },
    /// The same for one item, which the batch no longer counts.
    Remove {
        id: BatchId,
        item: RequestId,
        interrupt: bool,
    },
    /// Puts more items at its end, such as those that were left out. An item
    /// that was left out makes way for the one that is about the same.
    Add {
        id: BatchId,
        items: Vec<AskedItem>,
    },
    SetAtATime {
        id: BatchId,
        at_a_time: u16,
    },
    /// Goes on with a batch that paused.
    GoOn {
        id: BatchId,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Response {
    /// The batch a request was about, as it is afterwards.
    Batch(Box<Shown>),
    Batches(Vec<Summary>),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Start {
    pub id: BatchId,
    pub words: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub added: Option<String>,
    pub goal: Goal,
    /// In the order they start.
    pub items: Vec<AskedItem>,
    pub at_a_time: u16,
    /// How each item's agent starts, and in which project.
    pub launch: Spec,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AskedItem {
    pub request: RequestId,
    pub subject: Subject,
}

/// A batch with what was asked for each of its items, in the same order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Shown {
    pub batch: Batch,
    pub requests: Vec<Asked>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Summary {
    pub id: BatchId,
    pub at_unix_ms: u64,
    /// The person's words, cut short when there are many.
    pub words: String,
    pub counts: Counts,
    /// Where it stands, in a line.
    pub line: String,
    pub paused: bool,
    pub stopped: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Batch {
    pub id: BatchId,
    pub at_unix_ms: u64,
    pub at_a_time: u16,
    pub items: Vec<Item>,
    /// It starts and sends nothing until the person says to go on.
    #[serde(default)]
    pub paused: bool,
    /// How many items in a row came to nothing.
    #[serde(default)]
    pub fruitless: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stopped_at_unix_ms: Option<u64>,
}

/// What a batch knows of one of its requests.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Item {
    pub request: RequestId,
    pub state: State,
    /// When its turn came. Written down before its agent is asked for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_at_unix_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub follow_ups: Vec<FollowUp>,
    /// Why nothing more is sent to its agent, once the batch gave up on it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gave_up: Option<GaveUp>,
    /// Follow-ups from before this don't count: the person has answered since.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub counts_from_unix_ms: Option<u64>,
    /// The person wants its agent interrupted, which is yet to be done.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub interrupt: bool,
    /// What a fresh reader made of its result. Nothing asks one yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reading: Option<Reading>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GaveUp {
    pub why: Why,
    pub at_unix_ms: u64,
}

/// One message of the batch to an item's agent. Written down before it is
/// sent, under the ID it is sent by.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FollowUp {
    pub message: MessageId,
    pub at_unix_ms: u64,
    /// How things stood, in the words the agent got.
    pub facts: String,
    /// The mailbox has it.
    pub posted: bool,
}

/// What an agent that only reads found missing from a result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "is", rename_all = "snake_case")]
pub enum Reading {
    Asked {
        request: RequestId,
    },
    Complete,
    Missing {
        what: String,
    },
    #[serde(other)]
    Unknown,
}

/// Where an item stands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "is", rename_all = "snake_case")]
pub enum State {
    /// No agent was started for it yet.
    Waiting {
        /// What for, other than its turn.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        on: Option<Wait>,
        /// When that is expected, where someone says.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        until: Option<u64>,
    },
    /// Someone else was on it when its turn came, so it is not worked on. The
    /// person can add it again.
    LeftOut {
        by: HeldBy,
        /// It was finished or closed since.
        #[serde(default)]
        closed: bool,
    },
    Starting,
    /// Its agent has it.
    Working {
        /// What it waits for, where the agent itself does nothing.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        waits: Option<Wait>,
    },
    /// Its agent waits for the person's answer.
    Asks,
    /// Its pull requests are ready to merge.
    Ready {
        pull_requests: Vec<u64>,
    },
    /// A pull request of it is a draft with nothing else against it, which is
    /// as far as was asked.
    DraftReady {
        pull_requests: Vec<u64>,
        result_at_unix_ms: u64,
        /// The person has looked at it.
        seen: bool,
    },
    /// Its answer or mockup waits for the person to look at it.
    Look {
        result_at_unix_ms: u64,
    },
    NeedsYou {
        why: Why,
    },
    Finished {
        by: FinishedBy,
    },
    /// Closed without a merged change.
    ClosedUnmerged,
    /// The person stopped it, or the batch before it was finished.
    Stopped,
    /// The person took it out of the batch.
    Removed,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "is", rename_all = "snake_case")]
pub enum HeldBy {
    /// An agent that is at work there, or waits for the person.
    Session {
        session: TerminalId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
    },
    /// An open pull request would close the issue.
    PullRequest { number: u64 },
    /// Another batch works on it.
    Batch,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "is", rename_all = "snake_case")]
pub enum FinishedBy {
    PullRequest {
        number: u64,
    },
    /// A commit on the default branch closed the issue.
    Commit,
    /// The person looked at the result.
    Look,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Wait {
    /// Something its agent started and goes on after.
    Background,
    /// A turn is scheduled.
    Wakeup,
    /// The account has no usage left.
    Usage,
    Checks,
    /// A problem with its pull request is sent back to its agent apart from
    /// the batch.
    SendBack,
    /// How it stands on GitHub is not known yet.
    #[serde(rename = "github")]
    GitHub,
    /// The batch is paused.
    Paused,
    /// What is left of the usage is kept for the person.
    Reserve,
    #[serde(other)]
    Unknown,
}

/// Why an item needs the person.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "is", rename_all = "snake_case")]
pub enum Why {
    /// Its agent was told so often and it is still unfinished.
    AfterFollowUps {
        times: u32,
    },
    /// Its agent was told how things stood, and rests with nothing changed.
    NothingChanged,
    WaitedTooLong {
        on: Wait,
    },
    NotStarted {
        reason: String,
    },
    /// Its agent can be told nothing, or a problem that was sent back is
    /// still there.
    Problem {
        problem: SendBack,
    },
    /// The mailbox can't say whether a follow-up reached its agent, or can't
    /// deliver one.
    Undeliverable,
    /// Its pull request waits for a review.
    AwaitsReview {
        number: u64,
    },
    /// Its checks fail without its changes too.
    FailsOnBase {
        number: u64,
    },
    MergedIssueOpen {
        number: u64,
    },
    /// GitHub shows nothing by its number.
    Missing,
    #[serde(other)]
    Unknown,
}

/// How many items of a batch stand where. Those left out are not in `total`,
/// and those taken out are not counted.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Counts {
    pub total: u32,
    pub finished: u32,
    pub working: u32,
    /// Ready to merge.
    pub ready: u32,
    pub drafts: u32,
    pub needs_you: u32,
    pub waiting: u32,
    pub left_out: u32,
    /// Those of `left_out` that are still open, as far as is known.
    pub left_out_open: u32,
    pub closed_unmerged: u32,
    pub stopped: u32,
}

impl Batch {
    pub fn counts(&self) -> Counts {
        let mut counts = Counts::default();
        for item in &self.items {
            let count = match item.state {
                State::Removed => continue,
                State::Finished { .. } => &mut counts.finished,
                State::Starting | State::Working { .. } | State::Unknown => &mut counts.working,
                State::Ready { .. } => &mut counts.ready,
                State::DraftReady { .. } => &mut counts.drafts,
                State::Asks | State::Look { .. } | State::NeedsYou { .. } => &mut counts.needs_you,
                State::Waiting { .. } => &mut counts.waiting,
                State::LeftOut { closed, .. } => {
                    counts.left_out += 1;
                    counts.left_out_open += u32::from(!closed);
                    continue;
                }
                State::ClosedUnmerged => &mut counts.closed_unmerged,
                State::Stopped => &mut counts.stopped,
            };
            *count += 1;
            counts.total += 1;
        }
        counts
    }

    /// It in a line, such as `11 of 30 finished · 9 ready to merge · 2 need
    /// you`, with why nothing new starts.
    pub fn line(&self) -> String {
        let counts = self.counts();
        let mut line = counts.line();
        if self.is_over() && counts.left_out_open > 0 {
            line.push_str(&format!(", {} still open", counts.left_out_open));
        }
        if self.is_over() || counts.waiting == 0 {
            return line;
        }
        if self.paused {
            line.push_str(" · paused");
        } else if self.awaits_answers() {
            line.push_str(" · starts more once you answer");
        }
        line
    }

    /// Whether so many questions wait that nothing new starts.
    pub fn awaits_answers(&self) -> bool {
        let asks = self.items.iter().filter(|item| item.state == State::Asks);
        asks.count() >= QUESTIONS
    }

    /// Puts `request` at its end, in place of the item that was left out and is
    /// about the same.
    pub fn add(&mut self, request: RequestId, left_out: Option<RequestId>) {
        if self.items.iter().any(|item| item.request == request) {
            return;
        }
        if let Some(left_out) = left_out {
            self.remove(left_out, false);
        }
        self.items.push(Item::new(request));
    }

    /// Whether nothing more will come of it.
    pub fn is_over(&self) -> bool {
        self.stopped_at_unix_ms.is_some() || self.items.iter().all(|item| item.state.is_over())
    }

    /// Starts and sends nothing from now on.
    pub fn stop(&mut self, interrupt: bool, now_unix_ms: u64) {
        if self.is_over() {
            return;
        }
        self.stopped_at_unix_ms = Some(now_unix_ms);
        for item in &mut self.items {
            item.leave(State::Stopped, interrupt);
        }
    }

    /// Takes `request` out. `false` when it isn't here.
    pub fn remove(&mut self, request: RequestId, interrupt: bool) -> bool {
        let item = self.items.iter_mut().find(|item| item.request == request);
        item.map(|item| item.leave(State::Removed, interrupt))
            .is_some()
    }

    pub fn go_on(&mut self) {
        self.paused = false;
        self.fruitless = 0;
    }
}

impl Counts {
    fn line(&self) -> String {
        let mut line = format!("{} of {} finished", self.finished, self.total);
        let needs = if self.needs_you == 1 {
            "needs you"
        } else {
            "need you"
        };
        let drafts = if self.drafts == 1 {
            "draft ready"
        } else {
            "drafts ready"
        };
        for (count, says) in [
            (self.ready, "ready to merge"),
            (self.drafts, drafts),
            (self.working, "working"),
            (self.needs_you, needs),
            (self.waiting, "waiting"),
            (self.closed_unmerged, "closed without a merged change"),
            (self.stopped, "stopped"),
            (self.left_out, "left out"),
        ] {
            if count > 0 {
                line.push_str(&format!(" · {count} {says}"));
            }
        }
        line
    }
}

impl Item {
    pub const fn new(request: RequestId) -> Self {
        Self {
            request,
            state: State::Waiting {
                on: None,
                until: None,
            },
            turn_at_unix_ms: None,
            follow_ups: Vec::new(),
            gave_up: None,
            counts_from_unix_ms: None,
            interrupt: false,
            reading: None,
        }
    }

    fn leave(&mut self, state: State, interrupt: bool) {
        if self.state.is_over() && state != State::Removed {
            return;
        }
        self.interrupt = interrupt && self.turn_at_unix_ms.is_some() && !self.state.is_over();
        self.state = state;
    }

    /// Takes `step`, with its follow-up and its start still to be made.
    pub fn take(&mut self, step: &Step, now_unix_ms: u64) {
        self.state = step.state.clone();
        self.gave_up.clone_from(&step.gave_up);
        self.counts_from_unix_ms = step.counts_from_unix_ms;
        if step.act == Some(Act::Start) {
            self.turn_at_unix_ms.get_or_insert(now_unix_ms);
        }
    }

    /// Whether it takes one of the batch's places: an agent is at work on it
    /// or is about to be without the batch having a say, or its checks run. One
    /// that waits for usage starts by itself, so it keeps its place too.
    fn has_a_place(&self) -> bool {
        self.turn_at_unix_ms.is_some()
            && match self.state {
                State::Working { waits } => !matches!(waits, Some(Wait::Wakeup | Wait::Paused)),
                State::Waiting { .. } | State::Starting | State::Unknown => true,
                _ => false,
            }
    }
}

impl State {
    /// Whether it stays as it is.
    pub const fn is_over(&self) -> bool {
        matches!(
            self,
            Self::Finished { .. }
                | Self::ClosedUnmerged
                | Self::LeftOut { .. }
                | Self::Stopped
                | Self::Removed
        )
    }

    /// Where it stands, for its row.
    pub fn label(&self) -> String {
        match self {
            Self::Waiting { on: None, .. } => "Waiting for its turn".into(),
            Self::Waiting {
                on: Some(Wait::Reserve),
                ..
            } => "Keeps usage for you".into(),
            // Each view tells until when in its own reader's time.
            Self::Waiting { on: Some(on), .. } => format!("Waits for {}", on.on()),
            Self::LeftOut { by, .. } => match by {
                HeldBy::Session {
                    title: Some(title), ..
                } => format!("Left out: {title} is on it"),
                HeldBy::PullRequest { number } => {
                    format!("Left out: pull request #{number} would close it")
                }
                HeldBy::Batch => "Left out: another batch works on it".into(),
                HeldBy::Session { title: None, .. } | HeldBy::Unknown => {
                    "Left out: another agent is on it".into()
                }
            },
            Self::Starting => "Starting".into(),
            Self::Working { waits: None } | Self::Unknown => "Working".into(),
            Self::Working { waits: Some(wait) } => format!("Waits for {}", wait.on()),
            Self::Asks => "Its agent waits for your answer".into(),
            Self::Ready { .. } => "Ready to merge".into(),
            Self::DraftReady { .. } => "Draft ready".into(),
            Self::Look { .. } => "Ready for you to look at".into(),
            Self::NeedsYou { why } => why.label(),
            Self::Finished { .. } => "Finished".into(),
            Self::ClosedUnmerged => "Closed without a merged change".into(),
            Self::Stopped => "Stopped".into(),
            Self::Removed => "Removed".into(),
        }
    }
}

impl Wait {
    const fn on(self) -> &'static str {
        match self {
            Self::Background => "something its agent started",
            Self::Wakeup => "its agent's next turn",
            Self::Usage => "an account to have usage left",
            Self::Checks => "checks",
            Self::SendBack => "its agent to solve a problem with its pull request",
            Self::GitHub => "GitHub to say how it stands",
            Self::Paused => "you to go on with the batch",
            Self::Reserve => "usage that isn't kept for you",
            Self::Unknown => "something",
        }
    }
}

impl Why {
    pub fn label(&self) -> String {
        match self {
            Self::AfterFollowUps { times } => format!("Gave up after {times}: still unfinished"),
            Self::NothingChanged => "Gave up: its agent stopped and nothing changed".into(),
            Self::WaitedTooLong { on } => format!("Gave up: waited a day for {}", on.on()),
            Self::NotStarted { reason } => format!("Not started: {reason}"),
            Self::Problem { problem } => problem
                .label()
                .unwrap_or_else(|| "A problem with its pull request".into()),
            Self::Undeliverable => "cagents can't tell whether its agent was reached".into(),
            Self::AwaitsReview { number } => format!("Pull request #{number} waits for a review"),
            Self::FailsOnBase { number } => {
                format!("Checks of pull request #{number} fail without its changes too")
            }
            Self::MergedIssueOpen { number } => {
                format!("Merged #{number}, the issue is still open")
            }
            Self::Missing => "GitHub shows nothing by this number".into(),
            Self::Unknown => "Needs you".into(),
        }
    }

    /// Whether it says that starting an agent came to nothing, which it may
    /// for the next item too.
    const fn is_fruitless(&self) -> bool {
        matches!(
            self,
            Self::NothingChanged
                | Self::NotStarted { .. }
                | Self::Problem {
                    problem: SendBack::AgentCutOff
                }
        )
    }

    /// Whether the person themselves brought it about.
    const fn is_the_persons(&self) -> bool {
        matches!(
            self,
            Self::Problem {
                problem: SendBack::AgentClosed | SendBack::AgentStopped
            }
        )
    }
}

/// What the daemon sees of an item, besides what it wrote down.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Seen {
    pub request: Asked,
    /// `None` until GitHub was read.
    pub facts: Option<Facts>,
    /// Its agent, with those above it and those it started.
    pub agent: Agent,
    /// Who else is on it. Asked only before its turn.
    pub hold: Hold,
    /// When the person last told its agent something.
    pub answered_at_unix_ms: Option<u64>,
}

/// What GitHub said of an item, in one read. Names in it are safe to repeat on
/// one line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Facts {
    pub read_at_unix_ms: u64,
    pub subject: SubjectNow,
    /// For a pull request, that one. For an issue, those open that would close
    /// it and those its agent, or one that agent started, opened. Else the
    /// latter alone.
    pub pull_requests: Vec<PullRequestNow>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubjectNow {
    /// The request is about none.
    None,
    /// GitHub answered that it shows nothing by that number.
    Missing,
    OpenIssue,
    /// Closed by a merged pull request.
    ClosedByPullRequest(u64),
    /// Closed by a commit on the default branch.
    ClosedByCommit,
    ClosedOtherwise,
    /// The only one of [`Facts::pull_requests`].
    PullRequest,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullRequestNow {
    pub number: u64,
    pub state: PullRequestState,
    pub draft: bool,
    /// The commit it is at.
    pub head: String,
    /// Merging it closes the issue.
    pub closes: bool,
    /// What [`next_step`](crate::work::next_step::next_step) says of it, for a
    /// draft as though it were none.
    pub step: Option<NextStep>,
    /// Its conflicts, failed checks and reviews are sent back to its agent
    /// apart from the batch, as those of a draft never are.
    pub sent_back: bool,
    /// What stands against it, without checks that fail on its base too.
    pub against: Vec<Against>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Against {
    ChangesRequested,
    Conflicts { base: String },
    Failed { check: String },
    Cancelled,
    Unpushed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Agent {
    /// Not known.
    Unread,
    /// It, one above it or one it started is at work.
    Working,
    Asks,
    Waits {
        on: Wait,
        since_unix_ms: u64,
    },
    /// Nobody is at work and nothing is scheduled. Something left running,
    /// such as a server, changes nothing.
    Rests {
        /// Since when the daemon has seen it so.
        since_unix_ms: u64,
        /// When its last turn ended, which a restart doesn't change.
        ended_at_unix_ms: u64,
    },
    /// It can be told nothing, which only the person can change.
    Gone(Why),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Hold {
    Unread,
    Free,
    By(HeldBy),
}

/// What to do next with a batch. It is written down before any of it is done.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    /// One for each item, in their order.
    pub steps: Vec<Step>,
    pub paused: bool,
    pub fruitless: u8,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Step {
    pub state: State,
    pub gave_up: Option<GaveUp>,
    pub counts_from_unix_ms: Option<u64>,
    pub act: Option<Act>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Act {
    /// Start its agent. Asked again until the request says that it was, which
    /// starts no second one.
    Start,
    /// Tell its agent how things stand.
    FollowUp { facts: String },
}

/// Decides about each item of `batch` by what was `seen` of it, in the order
/// of the items, and about the batch as a whole.
pub fn plan(batch: &Batch, seen: &[Seen], now_unix_ms: u64) -> Plan {
    debug_assert_eq!(batch.items.len(), seen.len());
    let mut plan = Plan {
        steps: Vec::with_capacity(batch.items.len()),
        paused: batch.paused,
        fruitless: batch.fruitless,
    };
    for (item, seen) in batch.items.iter().zip(seen) {
        let step = if let State::LeftOut { by, closed: false } = &item.state {
            let closed =
                over(&seen.request, seen.facts.as_ref()).is_some_and(|state| state.is_over());
            item.stay(State::LeftOut {
                by: by.clone(),
                closed,
            })
        } else if batch.stopped_at_unix_ms.is_some() || item.state.is_over() {
            item.stay(item.state.clone())
        } else {
            item.next(seen, now_unix_ms)
        };
        plan.tally(item, &step);
        plan.steps.push(step);
    }
    if batch.stopped_at_unix_ms.is_some() {
        return plan;
    }
    if plan.paused {
        for (item, step) in batch.items.iter().zip(&mut plan.steps) {
            match step.act {
                Some(Act::FollowUp { .. }) => {
                    step.act = None;
                    step.state = State::working(Wait::Paused);
                }
                // One whose turn had come goes on with that.
                Some(Act::Start) if item.turn_at_unix_ms.is_none() => step.act = None,
                _ => {}
            }
        }
        return plan;
    }
    let mut after = batch.clone();
    for (item, step) in after.items.iter_mut().zip(&plan.steps) {
        item.state = step.state.clone();
    }
    let taken = after.items.iter().filter(|item| item.has_a_place()).count();
    let mut free = if after.awaits_answers() {
        0
    } else {
        usize::from(batch.at_a_time).saturating_sub(taken)
    };
    for (item, step) in batch.items.iter().zip(&mut plan.steps) {
        if item.turn_at_unix_ms.is_some() || step.act != Some(Act::Start) {
            continue;
        }
        if free > 0 {
            free -= 1;
            step.state = State::Starting;
        } else {
            step.act = None;
        }
    }
    plan
}

impl Plan {
    /// Counts what came to nothing, and pauses the batch before that happens
    /// to all of it.
    fn tally(&mut self, before: &Item, step: &Step) {
        if step.state == before.state
            || (before.gave_up.is_some() && before.gave_up == step.gave_up)
        {
            return;
        }
        match &step.state {
            State::NeedsYou { why } if why.is_fruitless() => {
                self.fruitless = self.fruitless.saturating_add(1);
                self.paused |= self.fruitless >= FRUITLESS_IN_A_ROW;
            }
            State::NeedsYou { why } if why.is_the_persons() => {}
            State::NeedsYou { .. }
            | State::Ready { .. }
            | State::DraftReady { .. }
            | State::Look { .. }
            | State::Finished { .. } => self.fruitless = 0,
            _ => {}
        }
    }
}

impl State {
    const fn working(wait: Wait) -> Self {
        Self::Working { waits: Some(wait) }
    }
}

/// What the pull requests of an item come to, the first of which decides.
#[derive(Debug, PartialEq, Eq)]
enum Verdict {
    Asks,
    Waits(Wait),
    NeedsYou(Why),
    /// Its agent has something left to do.
    Unfinished,
    DraftReady,
    Ready,
}

impl Verdict {
    const fn rank(&self) -> u8 {
        match self {
            Self::Asks => 0,
            Self::Waits(_) => 1,
            Self::NeedsYou(_) => 2,
            Self::Unfinished => 3,
            Self::DraftReady => 4,
            Self::Ready => 5,
        }
    }
}

impl Item {
    /// Goes on as before at `state`, with nothing to do.
    fn stay(&self, state: State) -> Step {
        Step {
            state,
            gave_up: self.gave_up.clone(),
            counts_from_unix_ms: self.counts_from_unix_ms,
            act: None,
        }
    }

    fn give_up(&self, why: Why, at_unix_ms: u64) -> Step {
        Step {
            gave_up: Some(GaveUp {
                why: why.clone(),
                at_unix_ms,
            }),
            ..self.stay(State::NeedsYou { why })
        }
    }

    /// What it goes on from: once the person has answered one that was given
    /// up, its agent can be told as often again.
    fn answered(&self, at_unix_ms: Option<u64>) -> Self {
        let mut item = self.clone();
        if let (Some(gave_up), Some(at)) = (&self.gave_up, at_unix_ms)
            && at > gave_up.at_unix_ms
        {
            item.gave_up = None;
            item.counts_from_unix_ms = Some(at);
        }
        item
    }

    fn next(&self, seen: &Seen, now_unix_ms: u64) -> Step {
        match &seen.request.start {
            Started::Started => self
                .answered(seen.answered_at_unix_ms)
                .follow(seen, now_unix_ms),
            Started::Starting => self.stay(State::Starting),
            Started::Failed { reason } => self.stay(State::NeedsYou {
                why: Why::NotStarted {
                    reason: reason.clone(),
                },
            }),
            Started::Stopped => self.stay(State::Stopped),
            Started::Unknown => self.stay(self.state.clone()),
            Started::Waiting { until } if self.turn_at_unix_ms.is_some() => Step {
                act: until
                    .is_none_or(|until| until <= now_unix_ms)
                    .then_some(Act::Start),
                ..self.stay(State::Waiting {
                    on: Some(Wait::Usage),
                    until: *until,
                })
            },
            Started::Waiting { .. } => self.before_its_turn(seen, now_unix_ms),
        }
    }

    /// Whether it may start. It may be finished already, or someone else's.
    fn before_its_turn(&self, seen: &Seen, now_unix_ms: u64) -> Step {
        if seen.request.goal == Goal::Unknown {
            return self.stay(self.state.clone());
        }
        if let Some(over) = over(&seen.request, seen.facts.as_ref()) {
            return self.stay(over);
        }
        let known = seen.request.subject.is_none()
            || seen
                .facts
                .as_ref()
                .is_some_and(|facts| facts.is_fresh(now_unix_ms));
        match &seen.hold {
            Hold::By(by) => self.stay(State::LeftOut {
                by: by.clone(),
                closed: false,
            }),
            Hold::Free if known => Step {
                act: Some(Act::Start),
                ..self.stay(State::Waiting {
                    on: None,
                    until: None,
                })
            },
            _ => self.stay(self.state.clone()),
        }
    }

    /// What comes next for an item whose agent was started.
    fn follow(&self, seen: &Seen, now_unix_ms: u64) -> Step {
        let facts = seen.facts.as_ref();
        if let Some(over) = over(&seen.request, facts) {
            return self.stay(over);
        }
        // Until more is known, it stays where it was.
        let as_before = || {
            self.stay(match &self.state {
                State::Waiting { .. } | State::Starting => State::Working { waits: None },
                state => state.clone(),
            })
        };
        let (since, ended_at, gone) = match &seen.agent {
            Agent::Unread => return as_before(),
            Agent::Working => return self.stay(State::Working { waits: None }),
            Agent::Asks => return self.stay(State::Asks),
            Agent::Waits { on, since_unix_ms } => {
                return self.wait(*on, Some(*since_unix_ms), now_unix_ms);
            }
            Agent::Rests {
                since_unix_ms,
                ended_at_unix_ms,
            } => (Some(*since_unix_ms), *ended_at_unix_ms, None),
            Agent::Gone(why) => (None, 0, Some(why)),
        };
        if let Some(since) = since {
            // One that was just told something has yet to begin.
            let told = self.follow_ups.last();
            if told.is_some_and(|told| told.at_unix_ms >= since) {
                return self.stay(State::Working { waits: None });
            }
            if now_unix_ms < since.saturating_add(QUIET_MS) {
                return as_before();
            }
        }
        let goal = seen.request.goal;
        if goal.ends_with_its_turn() {
            return self.stay(match gone {
                Some(why) => State::NeedsYou { why: why.clone() },
                None if seen.request.awaits_look(ended_at) => State::Look {
                    result_at_unix_ms: ended_at,
                },
                None => State::Finished {
                    by: FinishedBy::Look,
                },
            });
        }
        let Some(facts) = facts.filter(|facts| {
            facts.is_fresh(now_unix_ms) && since.is_none_or(|since| facts.read_at_unix_ms > since)
        }) else {
            return match self.state {
                State::Working { .. } | State::Starting | State::Waiting { .. } => {
                    self.stay(State::working(Wait::GitHub))
                }
                _ => as_before(),
            };
        };
        let open = || -> Vec<u64> { facts.open().map(|open| open.number).collect() };
        match (facts.verdict(goal), gone) {
            (Verdict::Ready, _) => {
                return self.stay(State::Ready {
                    pull_requests: open(),
                });
            }
            (Verdict::DraftReady, _) => {
                // One whose agent is gone was ready before it went.
                let result_at_unix_ms = match (&self.state, gone) {
                    (
                        State::DraftReady {
                            result_at_unix_ms, ..
                        },
                        Some(_),
                    ) => *result_at_unix_ms,
                    _ => ended_at,
                };
                return self.stay(State::DraftReady {
                    pull_requests: open(),
                    result_at_unix_ms,
                    seen: !seen.request.awaits_look(result_at_unix_ms),
                });
            }
            (Verdict::NeedsYou(why), _) => return self.stay(State::NeedsYou { why }),
            (_, Some(why)) => return self.stay(State::NeedsYou { why: why.clone() }),
            (Verdict::Asks, None) => return self.stay(State::Asks),
            (Verdict::Waits(on), None) => return self.wait(on, since, now_unix_ms),
            (Verdict::Unfinished, None) => {}
        }
        if let Some(gave_up) = &self.gave_up {
            let why = gave_up.why.clone();
            return self.stay(State::NeedsYou { why });
        }
        if self.follow_ups.iter().any(|told| !told.posted) {
            return self.stay(State::NeedsYou {
                why: Why::Undeliverable,
            });
        }
        let now = facts.said(seen.request.subject.as_ref());
        let from = self.counts_from_unix_ms.unwrap_or_default();
        let told: Vec<_> = self
            .follow_ups
            .iter()
            .filter(|told| told.at_unix_ms >= from)
            .collect();
        if told.last().is_some_and(|told| told.facts == now) {
            return self.give_up(Why::NothingChanged, now_unix_ms);
        }
        if told.len() >= FOLLOW_UPS {
            let times = u32::try_from(told.len()).unwrap_or(u32::MAX);
            return self.give_up(Why::AfterFollowUps { times }, now_unix_ms);
        }
        Step {
            act: Some(Act::FollowUp { facts: now }),
            ..self.stay(State::Working { waits: None })
        }
    }

    /// Waits, spending nothing, but not for ever. Usage comes back by itself.
    fn wait(&self, on: Wait, since_unix_ms: Option<u64>, now_unix_ms: u64) -> Step {
        if let Some(gave_up) = &self.gave_up {
            let why = gave_up.why.clone();
            return self.stay(State::NeedsYou { why });
        }
        let too_long = on != Wait::Usage
            && since_unix_ms
                .is_some_and(|since| now_unix_ms.saturating_sub(since) > WAITS_AT_MOST_MS);
        if too_long {
            self.give_up(Why::WaitedTooLong { on }, now_unix_ms)
        } else {
            self.stay(State::working(on))
        }
    }
}

/// Where a request stands that GitHub settled, whatever its agent does.
fn over(request: &Asked, facts: Option<&Facts>) -> Option<State> {
    // An answer or a mockup is still wanted, whatever became of its subject.
    if request.goal.ends_with_its_turn() {
        return None;
    }
    let facts = facts?;
    let merged = |number| State::Finished {
        by: FinishedBy::PullRequest { number },
    };
    let first = |state| {
        facts
            .pull_requests
            .iter()
            .find(|pull_request| pull_request.state == state)
    };
    match facts.subject {
        SubjectNow::Missing => Some(State::NeedsYou { why: Why::Missing }),
        SubjectNow::OpenIssue => None,
        SubjectNow::ClosedByPullRequest(number) => Some(merged(number)),
        SubjectNow::ClosedByCommit => Some(State::Finished {
            by: FinishedBy::Commit,
        }),
        SubjectNow::ClosedOtherwise => Some(State::ClosedUnmerged),
        SubjectNow::PullRequest => first(PullRequestState::Merged)
            .map(|it| merged(it.number))
            .or_else(|| first(PullRequestState::Closed).map(|_| State::ClosedUnmerged)),
        SubjectNow::None if first(PullRequestState::Open).is_some() => None,
        SubjectNow::None => first(PullRequestState::Merged).map(|it| merged(it.number)),
    }
}

impl Facts {
    fn is_fresh(&self, now_unix_ms: u64) -> bool {
        now_unix_ms.saturating_sub(self.read_at_unix_ms) <= FRESH_FOR_MS
    }

    fn open(&self) -> impl Iterator<Item = &PullRequestNow> {
        self.pull_requests
            .iter()
            .filter(|pull_request| pull_request.state == PullRequestState::Open)
    }

    /// What is left to do, by the pull requests that are open.
    fn verdict(&self, goal: Goal) -> Verdict {
        let of_each = self.open().map(|open| open.verdict(goal));
        of_each.min_by_key(Verdict::rank).unwrap_or_else(|| {
            let merged = self
                .pull_requests
                .iter()
                .find(|it| it.state == PullRequestState::Merged);
            match merged {
                Some(merged) if self.subject == SubjectNow::OpenIssue => {
                    Verdict::NeedsYou(Why::MergedIssueOpen {
                        number: merged.number,
                    })
                }
                _ => Verdict::Unfinished,
            }
        })
    }

    /// How things stand, for the agent. It says what is so and nothing about
    /// what to do, and changes only when that does.
    fn said(&self, subject: Option<&Subject>) -> String {
        let mut said = Vec::new();
        let issue = match subject {
            Some(Subject::Issue(key)) if self.subject == SubjectNow::OpenIssue => Some(key.number),
            _ => None,
        };
        if let Some(issue) = issue {
            said.push(format!("#{issue} is open."));
        }
        if self.open().next().is_none() {
            said.push(match issue {
                Some(_) => "No open pull request would close it.".into(),
                None => "No pull request is open for this.".into(),
            });
        }
        for pull_request in &self.pull_requests {
            said.push(pull_request.said());
            if let Some(issue) = issue
                && pull_request.state == PullRequestState::Open
                && !pull_request.closes
            {
                said.push(format!("Merging it doesn't close #{issue}."));
            }
        }
        said.join(" ")
    }
}

impl PullRequestNow {
    fn verdict(&self, goal: Goal) -> Verdict {
        match &self.step {
            Some(NextStep::ReadyToMerge(_) | NextStep::UnderWay(Going::AwaitsReview))
                if self.draft =>
            {
                if goal == Goal::Landed {
                    Verdict::Unfinished
                } else {
                    Verdict::DraftReady
                }
            }
            // Nothing is known that would settle it.
            None => Verdict::Waits(Wait::GitHub),
            Some(NextStep::ReadyToMerge(_)) if goal == Goal::Landed => Verdict::Unfinished,
            Some(NextStep::ReadyToMerge(_)) => Verdict::Ready,
            Some(NextStep::NeedsYou(need)) => match need {
                Need::Answer => Verdict::Asks,
                Need::Problem(problem) => Verdict::NeedsYou(Why::Problem {
                    problem: problem.clone(),
                }),
                Need::ChangesRequested | Need::Conflicts | Need::ChecksFailed(_)
                    if self.sent_back =>
                {
                    Verdict::Waits(Wait::SendBack)
                }
                Need::ChecksFailed(_) if self.against.is_empty() => {
                    Verdict::NeedsYou(Why::FailsOnBase {
                        number: self.number,
                    })
                }
                Need::ChangesRequested
                | Need::Conflicts
                | Need::ChecksFailed(_)
                | Need::ChecksCancelled
                | Need::Unpushed => Verdict::Unfinished,
            },
            Some(NextStep::UnderWay(going)) => match going {
                Going::SentBack => Verdict::Waits(Wait::SendBack),
                Going::Limited(_) => Verdict::Waits(Wait::Usage),
                Going::AtWork => Verdict::Waits(Wait::Background),
                Going::ChecksRunning(_) | Going::ChecksMayStart => Verdict::Waits(Wait::Checks),
                Going::Comparing | Going::Unread => Verdict::Waits(Wait::GitHub),
                Going::FailsOnBase(_) => Verdict::NeedsYou(Why::FailsOnBase {
                    number: self.number,
                }),
                Going::AwaitsReview => Verdict::NeedsYou(Why::AwaitsReview {
                    number: self.number,
                }),
            },
        }
    }

    fn said(&self) -> String {
        let number = self.number;
        match self.state {
            PullRequestState::Merged => return format!("Pull request #{number} is merged."),
            PullRequestState::Closed => {
                return format!("Pull request #{number} is closed without being merged.");
            }
            PullRequestState::Open => {}
        }
        let head = self.head.get(..7).unwrap_or(&self.head);
        let mut against = Vec::new();
        if self.draft {
            against.push("it is a draft".to_owned());
        }
        for one in &self.against {
            against.push(match one {
                Against::ChangesRequested => "a reviewer asked for changes".into(),
                Against::Conflicts { base } => format!("it conflicts with `{base}`"),
                Against::Cancelled => "its checks were cancelled".into(),
                Against::Unpushed => "it lacks commits that are only on this computer".into(),
                Against::Failed { .. } => continue,
            });
        }
        let mut failed: Vec<_> = self
            .against
            .iter()
            .filter_map(|one| match one {
                Against::Failed { check } => Some(format!("`{check}`")),
                _ => None,
            })
            .collect();
        failed.sort_unstable();
        match failed.as_slice() {
            [] => {}
            [check] => against.push(format!("its check {check} failed")),
            _ => {
                let more = failed.split_off(failed.len().min(NAMED)).len();
                if more > 0 {
                    failed.push(format!("{more} more"));
                }
                let last = failed.pop().unwrap_or_default();
                against.push(format!(
                    "its checks {} and {last} failed",
                    failed.join(", ")
                ));
            }
        }
        if against.is_empty() && matches!(self.step, Some(NextStep::ReadyToMerge(_))) {
            against.push("nothing stands against merging it".into());
        }
        let against = if against.is_empty() {
            String::new()
        } else {
            format!("; {}", against.join("; "))
        };
        format!("Pull request #{number} is open at {head}{against}.")
    }
}

#[cfg(test)]
mod tests;
