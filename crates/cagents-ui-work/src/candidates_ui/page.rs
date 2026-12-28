//! One candidate's page: what it is and who filed it, its timeline, its
//! commits and the files it changes, and where the user tells an agent what
//! to do next.
//!
//! The timeline and the candidate come from the daemon; the commits and the
//! diff from Git. Each arrives as an [`Action`] answering an [`Effect`] the
//! application carried out off the update thread, tagged so an answer that a
//! newer read overtook is dropped.
//!
//! A branch nothing was filed from has the page too, with only the commits
//! and the files: there Git alone says what it is ([`super::branch`]).

mod view;

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::PathBuf,
    sync::Arc,
};

use cosmic::{
    iced::widget::{markdown, text_editor},
    widget,
};
use uuid::Uuid;

use super::{Session, git};
use crate::{
    agent::Provider,
    candidates::{
        Candidate, CandidateId, Event, EventKind, Feedback, FeedbackDelivery, FeedbackDestination,
        FeedbackReceipt, InlineComment, MAX_TEXT_BYTES, Revision, SessionStatus, TimelinePage,
        UnconfirmedFeedback, UnsentFeedback,
    },
    diff_view::{DiffRowKind, RenderedDiff},
    live_read::{LiveRead, Ticket},
    model::{ChannelId, TerminalId},
    settings::SyntaxTheme,
    steward_ui,
};

pub(super) use view::Context;

/// How many events a timeline read asks for.
pub const TIMELINE_PAGE: u16 = 50;
/// How often an open page is checked while it is on screen: sooner than the
/// list, as feedback's delivery and the agents' replies arrive there. A
/// check is one small revision request; the page is read only when it moved.
pub const PAGE_POLL: std::time::Duration = std::time::Duration::from_secs(5);
/// How long an open page reads everything at each check for a chat that hasn't
/// started. Its start moves no revision, so a check wouldn't tell of it. One
/// that waits longer, or never says that it started, is left to the full read
/// of every page once a minute.
pub const STARTS_WITHIN: std::time::Duration = std::time::Duration::from_secs(120);
/// How often the page of a branch nothing was filed from is read again: each
/// time takes Git, which nothing tells of what isn't committed.
const BRANCH_POLL: std::time::Duration = std::time::Duration::from_secs(15);
/// Unchanged lines kept beside each change when the rest fold away.
const CONTEXT: usize = 3;

/// Why feedback that was on its way when the window went is held back: it may
/// have arrived, which the timeline settles once it is read.
const UNHEARD: &str = "cagents closed before hearing that it arrived";

/// The feedback composer, which `c` focuses.
pub const COMPOSER_ID: &str = "candidates.composer";
pub(super) const DESTINATION_CONTROL_ID: &str = "candidates.destination";
pub(super) const DISMISS_CONTROL_ID: &str = "candidates.dismiss";
pub(super) const STEWARD_CONTROL_ID: &str = "candidates.steward";
pub(super) const BACK_ID: &str = "candidates.back";
pub(super) const DRAFT_ID: &str = "candidates.draft";
pub(super) const FILES_ID: &str = "candidates.files";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PageTab {
    #[default]
    Conversation,
    Commits,
    Files,
}

/// Who feedback goes to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Destination {
    /// The agent that filed the candidate, in its own session.
    Author,
    /// A new session in the candidate's worktree and channel, on this
    /// provider, or the one cagents chooses.
    New(Option<Provider>),
}

impl Destination {
    fn wire(self) -> FeedbackDestination {
        match self {
            Self::Author => FeedbackDestination::Author,
            Self::New(provider) => FeedbackDestination::NewSession {
                provider,
                account: None,
            },
        }
    }

    fn from_wire(destination: &FeedbackDestination) -> Self {
        match destination {
            FeedbackDestination::Author => Self::Author,
            FeedbackDestination::NewSession { provider, .. } => Self::New(*provider),
        }
    }
}

/// An inline comment the user has written and not yet sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Draft {
    pub file: PathBuf,
    /// One-based, in the file as of `commit`.
    pub line: u32,
    pub commit: String,
    pub text: String,
}

impl Draft {
    fn comment(&self) -> InlineComment {
        InlineComment {
            file: self.file.clone(),
            line: self.line,
            commit: self.commit.clone(),
            text: self.text.clone(),
        }
    }
}

/// What the person wrote on a page and has not sent, kept while they look
/// elsewhere so that leaving a page never loses it.
#[derive(Debug)]
pub(super) struct Unsent {
    composer: String,
    destination: Option<Destination>,
    drafts: Vec<Draft>,
    /// Feedback on its way: what it says is still among the rest, until its
    /// answer tells whether it arrived.
    sending: Option<Outgoing>,
    failed: Option<(Outgoing, String)>,
}

impl Unsent {
    pub(super) fn has_drafts(&self) -> bool {
        !self.drafts.is_empty()
    }

    pub(super) fn is_sending(&self) -> bool {
        self.sending.is_some()
    }

    /// This as the window saves it.
    pub(super) fn saved(&self) -> UnsentFeedback {
        UnsentFeedback {
            comment: self.composer.clone(),
            destination: self.destination.map(Destination::wire),
            review: self.drafts.iter().map(Draft::comment).collect(),
            unconfirmed: match (&self.sending, &self.failed) {
                (Some(outgoing), _) => Some(outgoing.unconfirmed(None)),
                (None, Some((outgoing, error))) => Some(outgoing.unconfirmed(Some(error.clone()))),
                (None, None) => None,
            },
        }
    }

    /// Whether this is the feedback the answer to `id` is for.
    pub(super) fn awaits(&self, id: Uuid) -> bool {
        self.sending
            .as_ref()
            .is_some_and(|outgoing| outgoing.id == id)
    }
}

impl From<UnsentFeedback> for Unsent {
    fn from(saved: UnsentFeedback) -> Self {
        Self {
            composer: saved.comment,
            destination: saved.destination.as_ref().map(Destination::from_wire),
            drafts: saved
                .review
                .into_iter()
                .map(|comment| Draft {
                    file: comment.file,
                    line: comment.line,
                    commit: comment.commit,
                    text: comment.text,
                })
                .collect(),
            sending: None,
            failed: saved.unconfirmed.map(|unconfirmed| {
                (
                    Outgoing {
                        id: unconfirmed.id,
                        feedback: unconfirmed.feedback,
                        destination: unconfirmed.destination,
                    },
                    unconfirmed.failure.unwrap_or_else(|| UNHEARD.to_owned()),
                )
            }),
        }
    }
}

/// Whether a draft is the inline comment a review sent.
fn sent_as(draft: &Draft, comment: &InlineComment) -> bool {
    draft.file == comment.file
        && draft.line == comment.line
        && draft.commit == comment.commit
        && draft.text == comment.text
}

/// Whether the timeline says that feedback arrived, so that it needn't be sent
/// again. Feedback still being delivered hasn't, unless nobody heard its end:
/// then the daemon has it, and says itself what becomes of it.
fn has_arrived(delivery: &FeedbackDelivery, unheard: bool) -> bool {
    match delivery {
        FeedbackDelivery::Sent { .. }
        | FeedbackDelivery::Started { .. }
        | FeedbackDelivery::AuthorMailbox { state: Some(_), .. } => true,
        FeedbackDelivery::Pending => unheard,
        // The author's mailbox no longer has a message without a state.
        FeedbackDelivery::Failed(_)
        | FeedbackDelivery::FailedToStart { .. }
        | FeedbackDelivery::AuthorMailbox { state: None, .. } => false,
    }
}

/// Feedback on its way, kept whole so a retry is the same request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outgoing {
    pub id: Uuid,
    pub feedback: Feedback,
    pub destination: FeedbackDestination,
}

impl Outgoing {
    fn unconfirmed(&self, failure: Option<String>) -> UnconfirmedFeedback {
        UnconfirmedFeedback {
            id: self.id,
            feedback: self.feedback.clone(),
            destination: self.destination.clone(),
            failure,
        }
    }
}

/// The comment being written on a line, which it names as its draft will:
/// the comparison may change before it is saved.
#[derive(Debug)]
pub(super) struct Editing {
    file: PathBuf,
    line: u32,
    commit: String,
    content: text_editor::Content,
    /// The draft this edits, if any.
    replaces: Option<usize>,
}

impl Editing {
    /// Whether this open editor holds the inline comment a review just sent.
    fn sent_as(&self, comment: &InlineComment) -> bool {
        self.file == comment.file
            && self.line == comment.line
            && self.commit == comment.commit
            && self.content.text().trim() == comment.text.as_str()
    }

    /// Puts what the comment says among `drafts`. One cleared of its text
    /// takes its draft with it, whose place is returned.
    fn keep_in(&self, drafts: &mut Vec<Draft>) -> Option<usize> {
        let text = self.content.text().trim().to_owned();
        match self.replaces.filter(|index| *index < drafts.len()) {
            Some(index) if text.is_empty() => {
                drafts.remove(index);
                return Some(index);
            }
            Some(index) => drafts[index].text = text,
            None if text.is_empty() => {}
            // New, or the draft it edited was sent meanwhile.
            None => drafts.push(Draft {
                file: self.file.clone(),
                line: self.line,
                commit: self.commit.clone(),
                text,
            }),
        }
        None
    }
}

/// What a page read brings back.
#[derive(Debug, Clone)]
pub struct Shown {
    pub candidate: Candidate,
    pub timeline: TimelinePage,
    pub sessions: Vec<Session>,
    /// The daemon's revision of the candidates, read before the candidate.
    pub revision: Option<Revision>,
}

#[derive(Debug, Clone, Default)]
pub(super) enum Load<T> {
    #[default]
    Idle,
    Loading,
    Ready(T),
    Failed(String),
}

impl<T> Load<T> {
    fn ready(&self) -> Option<&T> {
        match self {
            Self::Ready(value) => Some(value),
            _ => None,
        }
    }
}

/// One line of the Files changed tab, by position in the comparison.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Line {
    File(usize),
    /// A file's diff has not arrived, or has no text.
    Note(usize),
    Row {
        file: usize,
        row: usize,
    },
    /// Unchanged rows folded away: the run, and how many rows it hides.
    Fold {
        file: usize,
        run: usize,
        hidden: usize,
    },
    Draft(usize),
    Editor,
}

impl Line {
    fn key(self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        match self {
            Self::File(file) => (0u8, file).hash(&mut hasher),
            Self::Note(file) => (1u8, file).hash(&mut hasher),
            Self::Row { file, row } => (2u8, file, row).hash(&mut hasher),
            Self::Fold { file, run, .. } => (3u8, file, run).hash(&mut hasher),
            Self::Draft(draft) => (4u8, draft).hash(&mut hasher),
            Self::Editor => 5u8.hash(&mut hasher),
        }
        hasher.finish()
    }
}

#[derive(Debug, Clone)]
pub enum Action {
    Tab(PageTab),
    /// The answer to a page read: `None` when the revision it checked
    /// first was the one the page shown was read at.
    Shown(Ticket, Result<Option<Box<Shown>>, String>),
    Earlier,
    EarlierRead(Result<TimelinePage, String>),
    /// Where the branch and its base are now.
    Tips(Result<git::Tips, String>),
    Commits(Result<git::Log, String>),
    Described(HashMap<String, git::Commit>),
    Compared(Result<Arc<git::Comparison>, String>),
    /// Rendered diffs, for the render with this ticket.
    Rendered(u64, Vec<(usize, Arc<RenderedDiff>)>),
    ToggleFile(usize),
    Unfold(usize, usize),
    Compose(text_editor::Action),
    FocusComposer,
    /// Shows what the person wrote and has not sent, where they wrote it.
    FocusUnsent,
    DestinationMenu(bool),
    Destination(Destination),
    Send,
    SendReview,
    Retry,
    /// Retries a failed page or tab read.
    RetryRead,
    /// Gives up on the feedback that failed. What it says stays where it was
    /// written, to change or remove there.
    DismissFailure,
    /// Sends the failed feedback to a new session instead of its stopped
    /// author.
    SendElsewhere,
    /// Sends the timeline's undelivered feedback at this sequence again,
    /// under its own identity, so the daemon settles it once.
    Resend(i64),
    /// Sends the timeline's undelivered feedback at this sequence to a new
    /// session instead.
    Redirect(i64),
    Sent(Uuid, Result<FeedbackReceipt, String>),
    /// Starts a comment on a line of a file, by its new line number.
    Comment(usize, u32),
    EditDraft(usize),
    Draft(text_editor::Action),
    SaveDraft,
    /// Escape in the comment being written closes it. What it says stays, as
    /// it does on turning to another line.
    CloseDraft,
    /// Drops what the comment being written says.
    CancelDraft,
    RemoveDraft(usize),
    StewardMenu(bool),
    Steward(steward_ui::Command),
    /// Why the steward queue couldn't be changed as asked here.
    StewardFailed {
        what: &'static str,
        error: String,
    },
    DismissMenu(bool),
    Discard {
        delete_worktree: bool,
    },
    Discarded(bool, Result<Box<Candidate>, String>),
    OpenPullRequest,
    /// Open an existing pull request for this candidate in the review pane
    /// when possible, or on GitHub otherwise.
    ViewPullRequest {
        number: Option<u64>,
        url: String,
    },
    /// Opens the worktree of a branch nothing was filed from.
    OpenWorktree,
    OpenChannel,
    ChannelReady(Result<Box<Candidate>, String>),
    OpenSession(TerminalId),
    OpenCreatingTurn,
    /// Opens the channel the authoring agent worked in.
    GoToChannel(ChannelId),
    OpenUrl(String),
    /// Back to the list; the list handles it.
    Back,
    /// Escape closed the open menu or draft: focus returns to its opener.
    Dismiss(widget::Id),
}

impl Action {
    pub(super) fn closes_menu(&self) -> bool {
        matches!(
            self,
            Self::DestinationMenu(false)
                | Self::StewardMenu(false)
                | Self::DismissMenu(false)
                | Self::Dismiss(_)
        )
    }

    pub fn is_reply(&self) -> bool {
        matches!(
            self,
            Self::Shown(..)
                | Self::EarlierRead(_)
                | Self::Tips(_)
                | Self::Commits(_)
                | Self::Described(_)
                | Self::Compared(_)
                | Self::Rendered(..)
                | Self::Sent(..)
                | Self::StewardFailed { .. }
                | Self::Discarded(..)
                | Self::ChannelReady(_)
        )
    }

    /// Whether this answers a change the person asked for, not a read.
    pub(super) fn answers_change(&self) -> bool {
        matches!(
            self,
            Self::Sent(..)
                | Self::StewardFailed { .. }
                | Self::Discarded(..)
                | Self::ChannelReady(_)
        )
    }
}

/// What only the application can do for a page.
#[derive(Debug, Clone)]
pub enum Effect {
    Focus(widget::Id),
    ReturnFocus(widget::Id),
    /// Read the daemon's revision of the candidates and, unless it is
    /// `known`, the candidate, its newest events and the live sessions,
    /// answering [`Action::Shown`] with this ticket.
    Show {
        id: CandidateId,
        ticket: Ticket,
        known: Option<Revision>,
    },
    /// Read the events before `before`, answering [`Action::EarlierRead`].
    Earlier {
        id: CandidateId,
        before: i64,
    },
    /// Read where the candidate's branch and base are, answering
    /// [`Action::Tips`].
    Tips(Box<Candidate>),
    /// Read the candidate's commits, answering [`Action::Commits`].
    Commits(Box<Candidate>),
    /// Read these commits' subjects, answering [`Action::Described`].
    Describe {
        project: PathBuf,
        oids: Vec<String>,
    },
    /// Read what the candidate changes, answering [`Action::Compared`].
    Compare(Box<Candidate>),
    /// The same for a branch nothing was filed from, with what isn't
    /// committed.
    CompareBranch(Box<Candidate>),
    /// Render these files' diffs, answering [`Action::Rendered`] with this
    /// ticket.
    Render {
        comparison: Arc<git::Comparison>,
        files: Vec<usize>,
        theme: SyntaxTheme,
        ticket: u64,
    },
    /// Record that the user has seen the candidate as of this update.
    MarkViewed {
        id: CandidateId,
        through_ms: u64,
    },
    /// Send feedback, answering [`Action::Sent`].
    Feedback {
        id: CandidateId,
        outgoing: Outgoing,
    },
    /// Change the steward queue, answering [`Action::StewardFailed`] when that
    /// fails, or open the agent that works on it.
    Steward(steward_ui::Command),
    /// Dismiss the candidate, answering [`Action::Discarded`].
    Discard {
        id: CandidateId,
        delete_worktree: bool,
    },
    /// Ask to delete this worktree, through the sidebar's own checks.
    DeleteWorktree(PathBuf),
    /// Open this worktree.
    OpenWorktree(PathBuf),
    /// Open the candidate's channel, creating it first, answering
    /// [`Action::ChannelReady`].
    EnsureChannel(CandidateId),
    OpenChannel(ChannelId),
    OpenSession(TerminalId),
    /// Open the session and show the turn in which it filed the candidate.
    RevealTurn {
        session: TerminalId,
        item: Option<String>,
    },
    /// Open the pull request dialog for the candidate's worktree, filled in
    /// from it.
    CreatePullRequest(Box<Candidate>),
    /// Open an existing pull request for this candidate in the review pane
    /// when possible, or on GitHub otherwise.
    OpenPullRequest {
        project: Option<PathBuf>,
        number: Option<u64>,
        url: String,
    },
    OpenUrl(String),
}

/// Exponential retry backoff for a failed Git tab read, reusing the live-read
/// backoff schedule so permanent Git failures (such as a deleted branch) do
/// not hammer Git on every 5 s page poll while explicit user actions still
/// retry immediately.
#[derive(Debug, Default)]
struct TabRetry {
    failures: u32,
    failed_at: Option<std::time::Instant>,
    /// The failures since the last answer, which asking again at once doesn't
    /// forget as it does the wait.
    missed: u32,
    error: String,
    /// When the last answer came, by the wall clock.
    read_ms: Option<u64>,
}

impl TabRetry {
    fn record_failure(&mut self, now: std::time::Instant, error: String) {
        self.failures = self.failures.saturating_add(1);
        self.failed_at = Some(now);
        self.missed = self.missed.saturating_add(1);
        self.error = error;
    }

    fn answered(&mut self) {
        *self = Self {
            read_ms: Some(crate::live_read::now_ms()),
            ..Self::default()
        };
    }

    /// Why what is shown may be out of date. One failure alone, as while
    /// another Git command holds a lock, is made up for by the next read.
    fn stale(&self) -> Option<&str> {
        (self.missed >= 2).then_some(self.error.as_str())
    }

    fn reset(&mut self) {
        self.failures = 0;
        self.failed_at = None;
    }

    fn ready(&self, now: std::time::Instant) -> bool {
        self.failed_at.is_none_or(|at| {
            now.saturating_duration_since(at) >= crate::live_read::retry_wait(self.failures)
        })
    }

    #[cfg(any(test, feature = "test-support"))]
    fn age(&mut self, by: std::time::Duration) {
        if let Some(at) = &mut self.failed_at {
            *at = at.checked_sub(by).unwrap_or(*at);
        }
    }
}

#[derive(Debug)]
pub struct Page {
    id: CandidateId,
    /// Whether nothing was filed: this is a branch, which `candidate` only
    /// describes. It has no conversation, nobody to send feedback to, and
    /// nothing the daemon knows of it.
    branch: bool,
    candidate: Option<Candidate>,
    /// The candidate's read: in flight, when it last succeeded, and why
    /// it last failed while what is shown was read before.
    read: LiveRead<Revision>,
    sessions: Vec<Session>,
    sessions_changed: bool,
    events: BTreeMap<i64, Event>,
    /// The events of the last full read whose chat hadn't started, and since
    /// when the page has waited for them.
    starting: Option<(Vec<i64>, std::time::Instant)>,
    /// Where the next earlier page starts, while there is one.
    earlier: Option<i64>,
    reading_earlier: bool,
    markdown: HashMap<i64, Arc<[markdown::Item]>>,
    description: Arc<[markdown::Item]>,
    fences: crate::code_fence::Fences,
    subjects: HashMap<String, git::Commit>,
    tab: PageTab,
    /// Whether the daemon's candidates changed since the branch's tips were
    /// last read. It need not have been this one, and its timeline doesn't
    /// tell: a branch set back to an older commit records no event. So the
    /// tips say whether the commits and changes shown are out of date.
    tips_due: bool,
    tips_reading: bool,
    tips_retry: TabRetry,
    commits: Load<git::Log>,
    /// Whether a read of the commits is in flight. One starts only once the
    /// last has answered, so an older answer never replaces a newer one.
    commits_reading: bool,
    commits_stale: bool,
    commits_retry: TabRetry,
    comparison: Load<Arc<git::Comparison>>,
    /// As `commits_reading`, for the changes.
    comparison_reading: bool,
    comparison_stale: bool,
    comparison_retry: TabRetry,
    diffs: HashMap<usize, Arc<RenderedDiff>>,
    rendering: bool,
    /// Names the render in flight; a restart outdates it.
    render_ticket: u64,
    collapsed: HashSet<usize>,
    unfolded: HashSet<(usize, usize)>,
    lines: Vec<Line>,
    composer: text_editor::Content,
    destination: Option<Destination>,
    menu: Option<&'static str>,
    sending: Option<Outgoing>,
    /// Feedback that failed, to send again as it was.
    failed: Option<(Outgoing, String)>,
    drafts: Vec<Draft>,
    editing: Option<Editing>,
    discarding: bool,
    ensuring_channel: bool,
    /// Why the last action failed.
    notice: Option<String>,
    theme: SyntaxTheme,
}

impl Page {
    pub(super) fn new(
        id: CandidateId,
        candidate: Option<Candidate>,
        sessions: Vec<Session>,
    ) -> Self {
        let description = candidate
            .as_ref()
            .map(|candidate| crate::code_fence::parse(&candidate.description))
            .unwrap_or_else(|| Arc::from([]));
        Self {
            id,
            branch: false,
            candidate,
            read: LiveRead::new(PAGE_POLL),
            sessions,
            sessions_changed: false,
            events: BTreeMap::new(),
            starting: None,
            earlier: None,
            reading_earlier: false,
            markdown: HashMap::new(),
            description,
            fences: crate::code_fence::Fences::default(),
            subjects: HashMap::new(),
            tab: PageTab::default(),
            tips_due: false,
            tips_reading: false,
            tips_retry: TabRetry::default(),
            commits: Load::Idle,
            commits_reading: false,
            commits_stale: false,
            commits_retry: TabRetry::default(),
            comparison: Load::Idle,
            comparison_reading: false,
            comparison_stale: false,
            comparison_retry: TabRetry::default(),
            diffs: HashMap::new(),
            rendering: false,
            render_ticket: 0,
            collapsed: HashSet::new(),
            unfolded: HashSet::new(),
            lines: Vec::new(),
            composer: text_editor::Content::new(),
            destination: None,
            menu: None,
            sending: None,
            failed: None,
            drafts: Vec::new(),
            editing: None,
            discarding: false,
            ensuring_channel: false,
            notice: None,
            theme: SyntaxTheme::default(),
        }
    }

    /// The page of a branch nothing was filed from, which `described` stands
    /// for, on the files it changes.
    pub(super) fn of_branch(described: Candidate) -> Self {
        Self {
            branch: true,
            read: LiveRead::new(BRANCH_POLL),
            tab: PageTab::Files,
            ..Self::new(described.id, Some(described), Vec::new())
        }
    }

    pub fn id(&self) -> CandidateId {
        self.id
    }

    pub fn candidate(&self) -> Option<&Candidate> {
        self.candidate.as_ref()
    }

    /// Where feedback goes unless the user chooses: the author while its
    /// session lives.
    pub fn destination(&self) -> Destination {
        self.destination.unwrap_or_else(|| {
            if self.author_reachable() {
                Destination::Author
            } else {
                Destination::New(None)
            }
        })
    }

    /// The checkout of the candidate's branch, while there is one.
    fn worktree(&self) -> Option<&std::path::Path> {
        self.candidate
            .as_ref()
            .filter(|candidate| !candidate.worktree_gone)
            .map(|candidate| candidate.worktree.as_path())
    }

    /// The lines a file's change adds and removes: as Git counted them, or
    /// for what isn't committed, as its diff has them.
    fn line_counts(&self, file: usize) -> Option<(u64, u64)> {
        let entry = self.comparison.ready()?.files.get(file)?;
        entry.added_lines.zip(entry.removed_lines).or_else(|| {
            match self.diffs.get(&file).map(Arc::as_ref) {
                Some(RenderedDiff::Text { model, .. }) => {
                    Some((model.additions.into(), model.deletions.into()))
                }
                _ => None,
            }
        })
    }

    fn author_reachable(&self) -> bool {
        self.candidate
            .as_ref()
            .is_some_and(|candidate| candidate.author.is_some() && !candidate.session_ended)
    }

    /// The sessions a page read brought, once, for the list to take.
    pub(super) fn sessions_changed(&self) -> Option<Vec<Session>> {
        self.sessions_changed.then(|| self.sessions.clone())
    }

    pub(super) fn set_sessions(&mut self, sessions: Vec<Session>) {
        self.sessions = sessions;
    }

    /// Restyles the diffs and fences for the window's syntax theme.
    pub fn set_theme(&mut self, theme: SyntaxTheme) -> Vec<Effect> {
        if self.theme == theme {
            return Vec::new();
        }
        self.theme = theme;
        self.sync_fences();
        // Diffs are coloured on the worker; they are read again in the new
        // theme.
        self.restart_render();
        self.relines();
        self.render_next()
    }

    /// Whether a comment on a line is open.
    pub(super) fn comment_open(&self) -> bool {
        self.editing.is_some()
    }

    /// The opener of the menu open on the page, if any.
    pub(super) fn open_menu(&self) -> Option<&'static str> {
        self.menu
    }

    /// Closes the open menu or line comment; whether there was one.
    pub(super) fn dismiss(&mut self) -> bool {
        self.menu.take().is_some()
    }

    /// Reads the candidate again when a read is due, so catching the view
    /// up reads only what fell due.
    pub(super) fn freshen(&mut self) -> Vec<Effect> {
        if self.read.due(std::time::Instant::now()) {
            self.start_read()
        } else {
            Vec::new()
        }
    }

    /// Reads the candidate again now, or, while a read is in flight that
    /// may predate what this is to show, as soon as it answers.
    pub(super) fn refresh(&mut self) -> Vec<Effect> {
        self.read.owe(std::time::Instant::now());
        self.start_read()
    }

    /// Owes the candidate a read regardless of age.
    pub(super) fn owe(&mut self, now: std::time::Instant) {
        self.read.owe(now);
    }

    /// Whether a read of the candidate is owed regardless of age.
    pub(super) fn owed(&self) -> bool {
        self.read.owed()
    }

    /// When the next read of the candidate falls due, while none is in
    /// flight.
    pub(super) fn due_at(&self) -> Option<std::time::Instant> {
        self.read.next()
    }

    fn start_read(&mut self) -> Vec<Effect> {
        let Some(ticket) = self.read.start() else {
            return Vec::new();
        };
        if self.branch {
            // The daemon has nothing to say of it.
            self.read.finish(ticket, std::time::Instant::now(), Ok(()));
            self.owe_branch();
            return self.load_tab(true, false);
        }
        let now = std::time::Instant::now();
        let awaits_start = self
            .starting
            .as_ref()
            .is_some_and(|(_, since)| now.saturating_duration_since(*since) < STARTS_WITHIN);
        vec![Effect::Show {
            id: self.id,
            ticket,
            known: self.read.revision(now).filter(|_| !awaits_start).copied(),
        }]
    }

    /// Notes which events from `first`, the earliest a full read answers with,
    /// show a chat that hasn't started. The wait begins anew only for another.
    fn await_starts(&mut self, first: Option<i64>) {
        let waiting: Vec<i64> = first
            .into_iter()
            .flat_map(|first| self.events.range(first..))
            .filter(|(_, event)| match &event.kind {
                EventKind::Feedback {
                    delivery:
                        FeedbackDelivery::Started {
                            agent,
                            session: None,
                        },
                    ..
                } => !self.has_begun(*agent),
                EventKind::SessionLinked { status, .. } => *status == SessionStatus::Pending,
                _ => false,
            })
            .map(|(sequence, _)| *sequence)
            .collect();
        let since = match &self.starting {
            Some((before, since)) if waiting.iter().all(|event| before.contains(event)) => *since,
            _ => std::time::Instant::now(),
        };
        self.starting = (!waiting.is_empty()).then_some((waiting, since));
    }

    /// Has what is shown of a branch read again.
    fn owe_branch(&mut self) {
        self.tips_due |= self.commits.ready().is_some();
        // What isn't committed changes without the tips.
        self.comparison_stale |= self.comparison.ready().is_some();
    }

    /// Why what the shown tab has of a branch may be out of date, when it was
    /// last read, and whether it is being read now.
    fn stale_branch(&self) -> Option<(&str, Option<u64>, bool)> {
        if !self.branch {
            return None;
        }
        match self.tab {
            PageTab::Conversation => None,
            PageTab::Commits => {
                self.commits.ready()?;
                let read_ms = self.tips_retry.read_ms.max(self.commits_retry.read_ms);
                // The tips wait for a comparison still being read.
                let reading = self.tips_reading || self.commits_reading || self.comparison_reading;
                Some((self.tips_retry.stale()?, read_ms, reading))
            }
            PageTab::Files => {
                self.comparison.ready()?;
                let retry = &self.comparison_retry;
                Some((retry.stale()?, retry.read_ms, self.comparison_reading))
            }
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(super) fn reading_ticket(&self) -> Option<Ticket> {
        self.read.in_flight()
    }

    /// Makes the candidate's read `by` older than it is, for tests.
    #[cfg(any(test, feature = "test-support"))]
    pub fn age(&mut self, by: std::time::Duration) {
        self.read.age(by);
        if let Some((_, since)) = &mut self.starting {
            *since = since.checked_sub(by).unwrap_or(*since);
        }
        self.tips_retry.age(by);
        self.commits_retry.age(by);
        self.comparison_retry.age(by);
    }

    pub(super) fn update(&mut self, action: Action, local: bool) -> Vec<Effect> {
        self.sessions_changed = false;
        match action {
            Action::Tab(tab) => {
                self.tab = tab;
                self.menu = None;
                self.load_tab(local, true)
            }
            Action::Shown(ticket, result) => {
                match self.read.finish(ticket, std::time::Instant::now(), result) {
                    Some(Some(shown)) if shown.candidate.id == self.id => {
                        self.read
                            .set_revision(shown.revision, std::time::Instant::now());
                        self.take(*shown, local)
                    }
                    // Nothing changed: a tab whose Git read failed retries
                    // once its backoff wait has elapsed.
                    Some(None) => self.load_tab(local, false),
                    Some(Some(_)) | None => Vec::new(),
                }
            }
            Action::Earlier => match self.earlier {
                Some(before) if !self.reading_earlier => {
                    self.reading_earlier = true;
                    self.notice = None;
                    vec![Effect::Earlier {
                        id: self.id,
                        before,
                    }]
                }
                _ => Vec::new(),
            },
            Action::EarlierRead(result) => {
                self.reading_earlier = false;
                match result {
                    Ok(page) => {
                        self.earlier = page.earlier;
                        let effects = self.merge(page.events);
                        self.sync_fences();
                        effects
                    }
                    Err(error) => {
                        self.notice = Some(format!(
                            "Earlier events couldn’t be read: {}",
                            crate::design::failure_cause(&error)
                        ));
                        Vec::new()
                    }
                }
            }
            Action::Tips(result) => {
                self.tips_reading = false;
                match result {
                    Ok(tips) => {
                        self.tips_retry.answered();
                        // A read still under way may be of either side of the
                        // move: its answer is held against the tips then.
                        self.tips_due |= self.commits_reading || self.comparison_reading;
                        self.commits_stale = !self.commits_reading
                            && self.commits.ready().is_some_and(|log| log.tips != tips);
                        // The tips don't tell what isn't committed.
                        self.comparison_stale = (self.branch && self.comparison_stale)
                            || !self.comparison_reading
                                && self
                                    .comparison
                                    .ready()
                                    .is_some_and(|comparison| !comparison.is_at(&tips));
                        self.load_tab(local, false)
                    }
                    Err(error) => {
                        // What is shown stays, and the tips are read again.
                        self.tips_due = true;
                        self.tips_retry
                            .record_failure(std::time::Instant::now(), error);
                        Vec::new()
                    }
                }
            }
            Action::Commits(result) => {
                self.commits_reading = false;
                self.commits = match result {
                    Ok(log) => {
                        self.commits_retry.answered();
                        for commit in &log.commits {
                            self.subjects.insert(commit.oid.clone(), commit.clone());
                        }
                        Load::Ready(log)
                    }
                    Err(error) => {
                        self.commits_retry
                            .record_failure(std::time::Instant::now(), error.clone());
                        Load::Failed(error)
                    }
                };
                self.load_tab(local, false)
            }
            Action::Described(subjects) => {
                self.subjects.extend(subjects);
                Vec::new()
            }
            Action::Compared(Ok(next)) if self.shows_same(&next) => {
                // The changes stay as they are, folds, diffs and scroll.
                self.comparison_reading = false;
                self.comparison_stale = false;
                self.comparison_retry.answered();
                self.load_tab(local, false)
            }
            Action::Compared(_) if self.holds_comparison() => {
                self.comparison_reading = false;
                self.comparison_stale = true;
                self.load_tab(local, false)
            }
            Action::Compared(Err(error)) if self.branch && self.comparison.ready().is_some() => {
                // What is shown stays, and is read again on the schedule. The
                // header says it is out of date once that fails too.
                self.comparison_reading = false;
                self.comparison_retry
                    .record_failure(std::time::Instant::now(), error);
                self.load_tab(local, false)
            }
            Action::Compared(result) => {
                self.comparison_reading = false;
                let mut diffs = HashMap::new();
                self.comparison = match result {
                    Ok(comparison) => {
                        self.comparison_retry.answered();
                        diffs = self.carry_over(&comparison);
                        Load::Ready(comparison)
                    }
                    Err(error) => {
                        self.comparison_retry
                            .record_failure(std::time::Instant::now(), error.clone());
                        Load::Failed(error)
                    }
                };
                self.restart_render();
                self.diffs = diffs;
                self.relines();
                let mut effects = self.render_next();
                effects.extend(self.load_tab(local, false));
                effects
            }
            Action::Rendered(ticket, diffs) => {
                // A render for an older comparison or theme is dropped.
                if ticket != self.render_ticket {
                    return Vec::new();
                }
                self.rendering = false;
                self.diffs.extend(diffs);
                self.relines();
                self.render_next()
            }
            Action::ToggleFile(file) => {
                if !self.collapsed.remove(&file) {
                    self.collapsed.insert(file);
                }
                self.relines();
                Vec::new()
            }
            Action::Unfold(file, run) => {
                self.unfolded.insert((file, run));
                self.relines();
                Vec::new()
            }
            Action::Compose(action) => {
                if self.sending.is_none() {
                    self.composer.perform(action);
                }
                Vec::new()
            }
            Action::FocusComposer => {
                self.tab = PageTab::Conversation;
                let mut effects = self.load_tab(local, true);
                effects.push(Effect::Focus(widget::Id::new(COMPOSER_ID)));
                effects
            }
            Action::FocusUnsent => {
                if !self.commenting() && self.drafts.is_empty() {
                    return self.update(Action::FocusComposer, local);
                }
                let mut effects = self.update(Action::Tab(PageTab::Files), local);
                effects.push(Effect::Focus(widget::Id::new(if self.editing.is_some() {
                    DRAFT_ID
                } else {
                    BACK_ID
                })));
                effects
            }
            Action::DestinationMenu(open) => {
                self.menu = open.then_some(DESTINATION_CONTROL_ID);
                Vec::new()
            }
            Action::Destination(destination) => {
                self.menu = None;
                self.destination = Some(destination);
                Vec::new()
            }
            Action::Send => {
                let text = self.composer.text();
                let text = text.trim();
                if text.is_empty() || self.sending.is_some() {
                    return Vec::new();
                }
                if text.len() > MAX_TEXT_BYTES {
                    self.notice = Some("Feedback is limited to 32 KB.".to_owned());
                    return Vec::new();
                }
                self.send(Feedback::Comment(text.to_owned()))
            }
            Action::SendReview => {
                if self.sending.is_some() {
                    return Vec::new();
                }
                let closed_editor = self.editing.is_some();
                if closed_editor {
                    self.keep_comment();
                    self.relines();
                }
                let mut effects = if self.drafts.is_empty() {
                    Vec::new()
                } else {
                    let comments = self.drafts.iter().map(Draft::comment).collect();
                    self.send(Feedback::Review(comments))
                };
                if closed_editor {
                    effects.extend(self.load_tab(local, false));
                }
                effects
            }
            Action::Retry => match self.failed.take() {
                Some((outgoing, _)) if self.sending.is_none() => {
                    self.sending = Some(outgoing.clone());
                    vec![Effect::Feedback {
                        id: self.id,
                        outgoing,
                    }]
                }
                failed => {
                    self.failed = failed;
                    Vec::new()
                }
            },
            Action::DismissFailure => {
                self.failed = None;
                // Only the conversation has the composer.
                let focus = match self.tab {
                    PageTab::Conversation => COMPOSER_ID,
                    PageTab::Commits | PageTab::Files => BACK_ID,
                };
                vec![Effect::Focus(widget::Id::new(focus))]
            }
            Action::RetryRead => {
                let mut effects = if self.candidate.is_none() || self.read.error().is_some() {
                    self.refresh()
                } else {
                    if self.branch {
                        self.owe_branch();
                    }
                    Vec::new()
                };
                effects.extend(self.load_tab(local, true));
                effects
            }
            Action::SendElsewhere => match self.failed.take() {
                Some((outgoing, _)) if self.sending.is_none() => {
                    self.destination = Some(Destination::New(None));
                    self.dispatch(Outgoing {
                        id: Uuid::new_v4(),
                        feedback: outgoing.feedback,
                        destination: Destination::New(None).wire(),
                    })
                }
                failed => {
                    self.failed = failed;
                    Vec::new()
                }
            },
            Action::Resend(sequence) | Action::Redirect(sequence) => {
                let elsewhere = matches!(action, Action::Redirect(_));
                let Some(EventKind::Feedback {
                    id,
                    feedback,
                    destination,
                    delivery,
                }) = self.events.get(&sequence).map(|event| &event.kind)
                else {
                    return Vec::new();
                };
                if self.sending.is_some() {
                    return Vec::new();
                }
                let outgoing = if elsewhere {
                    Outgoing {
                        id: Uuid::new_v4(),
                        feedback: feedback.clone(),
                        destination: Destination::New(None).wire(),
                    }
                } else {
                    Outgoing {
                        // A session that could not start is settled under its
                        // identity, so trying again starts one anew; anything
                        // else is retried as itself and delivered once.
                        id: match delivery {
                            FeedbackDelivery::FailedToStart { .. } => Uuid::new_v4(),
                            _ => *id,
                        },
                        feedback: feedback.clone(),
                        destination: destination.clone(),
                    }
                };
                self.dispatch(outgoing)
            }
            Action::Sent(id, result) => {
                let Some(outgoing) = self.sending.take_if(|outgoing| outgoing.id == id) else {
                    return Vec::new();
                };
                match result {
                    Ok(receipt) => {
                        let had_editor = self.editing.is_some();
                        self.clear_sent(&outgoing.feedback);
                        self.failed = None;
                        self.notice = match &receipt.delivery {
                            FeedbackDelivery::Failed(reason)
                            | FeedbackDelivery::FailedToStart { reason, .. } => {
                                Some(format!("Feedback was saved but not delivered: {reason}"))
                            }
                            _ => None,
                        };
                        let mut effects = self.merge(vec![receipt.event]);
                        self.sync_fences();
                        self.relines();
                        // The session it started joins the timeline on the
                        // next read; read now.
                        effects.extend(self.refresh());
                        if had_editor && self.editing.is_none() {
                            effects.extend(self.load_tab(local, false));
                        }
                        effects
                    }
                    Err(error) => {
                        self.failed = Some((outgoing, error));
                        // The page may have read its delivery while the
                        // answer was still to come.
                        let had_editor = self.editing.is_some();
                        self.settle_arrived();
                        if had_editor && self.editing.is_none() {
                            self.load_tab(local, false)
                        } else {
                            Vec::new()
                        }
                    }
                }
            }
            Action::Comment(file, line) => {
                let Some(comparison) = self.comparison.ready() else {
                    return Vec::new();
                };
                if comparison.files.get(file).is_none() {
                    return Vec::new();
                }
                let path = comparison.files[file].path.as_path().to_path_buf();
                let commit = comparison.head.clone();
                // Pressing the line again goes on with what is written there.
                if !self
                    .editing
                    .as_ref()
                    .is_some_and(|editing| editing.file == path && editing.line == line)
                {
                    self.keep_comment();
                    let replaces = self
                        .drafts
                        .iter()
                        .position(|draft| draft.file == path && draft.line == line);
                    let text =
                        replaces.map_or_else(String::new, |index| self.drafts[index].text.clone());
                    self.editing = Some(Editing {
                        file: path,
                        line,
                        commit,
                        content: text_editor::Content::with_text(&text),
                        replaces,
                    });
                    self.relines();
                }
                vec![Effect::Focus(widget::Id::new(DRAFT_ID))]
            }
            Action::EditDraft(index) => {
                if index >= self.drafts.len() {
                    return Vec::new();
                }
                let index = match self.keep_comment() {
                    Some(removed) if removed < index => index - 1,
                    _ => index,
                };
                let Some(draft) = self.drafts.get(index) else {
                    self.relines();
                    return Vec::new();
                };
                self.editing = Some(Editing {
                    file: draft.file.clone(),
                    line: draft.line,
                    commit: draft.commit.clone(),
                    content: text_editor::Content::with_text(&draft.text),
                    replaces: Some(index),
                });
                self.relines();
                vec![Effect::Focus(widget::Id::new(DRAFT_ID))]
            }
            Action::Draft(action) => {
                if let Some(editing) = &mut self.editing {
                    editing.content.perform(action);
                }
                Vec::new()
            }
            Action::SaveDraft => {
                if self.editing.is_none() {
                    return Vec::new();
                }
                self.keep_comment();
                self.relines();
                self.load_tab(local, false)
            }
            Action::CloseDraft => {
                // Closed with nothing in it, a comment saved before stays as
                // it was.
                if self.commenting() {
                    self.keep_comment();
                }
                self.editing = None;
                self.relines();
                self.load_tab(local, false)
            }
            Action::CancelDraft => {
                self.editing = None;
                self.relines();
                self.load_tab(local, false)
            }
            Action::RemoveDraft(index) => {
                if index < self.drafts.len() {
                    self.remove_draft(index);
                    self.settle_failed_review();
                    self.relines();
                }
                Vec::new()
            }
            Action::StewardMenu(open) => {
                self.menu = open.then_some(STEWARD_CONTROL_ID);
                Vec::new()
            }
            Action::Steward(command) => {
                self.menu = None;
                self.notice = None;
                vec![Effect::Steward(command)]
            }
            Action::StewardFailed { what, error } => {
                self.notice = Some(format!("{what} {}", crate::design::failure_cause(&error)));
                Vec::new()
            }
            Action::DismissMenu(open) => {
                self.menu = open.then_some(DISMISS_CONTROL_ID);
                Vec::new()
            }
            Action::Discard { delete_worktree } => {
                self.menu = None;
                if self.discarding {
                    return Vec::new();
                }
                self.discarding = true;
                self.notice = None;
                vec![Effect::Discard {
                    id: self.id,
                    delete_worktree,
                }]
            }
            Action::Discarded(delete_worktree, result) => {
                self.discarding = false;
                match result {
                    Ok(candidate) => {
                        let worktree = (delete_worktree && !candidate.worktree_gone)
                            .then(|| candidate.worktree.clone());
                        self.set_candidate(*candidate);
                        self.read.cancel();
                        let mut effects = self.refresh();
                        effects.extend(worktree.map(Effect::DeleteWorktree));
                        effects
                    }
                    Err(error) => {
                        self.notice = Some(format!(
                            "The candidate couldn’t be dismissed: {}",
                            crate::design::failure_cause(&error)
                        ));
                        Vec::new()
                    }
                }
            }
            Action::OpenPullRequest => match &self.candidate {
                Some(candidate) => vec![Effect::CreatePullRequest(Box::new(candidate.clone()))],
                None => Vec::new(),
            },
            Action::ViewPullRequest { number, url } => {
                let number = number.or_else(|| {
                    crate::github_identity::PullRequestKey::from_url(&url)
                        .ok()
                        .map(|key| key.number)
                });
                vec![Effect::OpenPullRequest {
                    project: self
                        .candidate
                        .as_ref()
                        .map(|candidate| candidate.project.clone()),
                    number,
                    url,
                }]
            }
            Action::OpenWorktree => self
                .worktree()
                .map(|worktree| Effect::OpenWorktree(worktree.to_owned()))
                .into_iter()
                .collect(),
            Action::OpenChannel => match self.candidate.as_ref().and_then(|c| c.channel) {
                Some(channel) => vec![Effect::OpenChannel(channel)],
                None if !self.ensuring_channel => {
                    self.ensuring_channel = true;
                    self.notice = None;
                    vec![Effect::EnsureChannel(self.id)]
                }
                None => Vec::new(),
            },
            Action::ChannelReady(result) => {
                self.ensuring_channel = false;
                match result {
                    Ok(candidate) => {
                        let channel = candidate.channel;
                        self.set_candidate(*candidate);
                        self.read.cancel();
                        let mut effects = self.refresh();
                        effects.extend(channel.map(Effect::OpenChannel));
                        effects
                    }
                    Err(error) => {
                        self.notice = Some(format!(
                            "The channel couldn’t be opened: {}",
                            crate::design::failure_cause(&error)
                        ));
                        Vec::new()
                    }
                }
            }
            Action::OpenSession(session) => vec![Effect::OpenSession(session)],
            Action::OpenCreatingTurn => {
                let Some((candidate, filed_by)) = self
                    .candidate
                    .as_ref()
                    .and_then(|candidate| Some((candidate, candidate.author.as_ref()?)))
                else {
                    return Vec::new();
                };
                // An author started again since goes on in another session.
                vec![Effect::RevealTurn {
                    session: super::author(candidate, &self.sessions)
                        .map_or(filed_by.session, |author| author.id),
                    item: filed_by.transcript_item.clone(),
                }]
            }
            Action::GoToChannel(channel) => vec![Effect::OpenChannel(channel)],
            Action::OpenUrl(url) => vec![Effect::OpenUrl(url)],
            Action::Back => Vec::new(),
            Action::Dismiss(opener) => {
                if self.menu.take().is_some() {
                    return vec![Effect::ReturnFocus(opener)];
                }
                if self.editing.is_some() {
                    return self.update(Action::CloseDraft, local);
                }
                Vec::new()
            }
        }
    }

    /// A review that failed goes with the last of its comments: once none
    /// is as it was sent, there is nothing of it left to send again.
    fn settle_failed_review(&mut self) {
        let drafts = &self.drafts;
        self.failed
            .take_if(|(outgoing, _)| match &outgoing.feedback {
                Feedback::Review(comments) => !comments
                    .iter()
                    .any(|comment| drafts.iter().any(|draft| sent_as(draft, comment))),
                Feedback::Comment(_) => false,
            });
    }

    /// Closes the comment being written, keeping what it says as a draft: as
    /// Save does, and as turning to another line does. One cleared of its
    /// text takes its draft with it, whose place is returned.
    fn keep_comment(&mut self) -> Option<usize> {
        let editing = self.editing.take()?;
        let removed = editing.keep_in(&mut self.drafts);
        if editing.replaces.is_some() {
            self.settle_failed_review();
        }
        removed
    }

    /// Whether the changes shown stay as they are while a comment is written
    /// on one of their lines: that line, and the editor on it, would move or
    /// go under the person typing. They are read again once it is done.
    fn holds_comparison(&self) -> bool {
        self.editing.is_some() && self.comparison.ready().is_some()
    }

    /// Whether newer changes wait for the comment being written.
    fn changes_wait(&self) -> bool {
        self.comparison_stale && self.holds_comparison()
    }

    /// Whether `next` is what the changes shown already are.
    fn shows_same(&self, next: &git::Comparison) -> bool {
        self.comparison
            .ready()
            .is_some_and(|shown| shown.is_same(next))
    }

    /// Keeps the files the person collapsed, and the runs they unfolded, as
    /// `next` takes the place of the changes shown: a file added or gone
    /// moves those listed after it. Returns the diffs that stay as they are,
    /// so that only the others are read again.
    fn carry_over(&mut self, next: &git::Comparison) -> HashMap<usize, Arc<RenderedDiff>> {
        let Some(shown) = self.comparison.ready() else {
            return HashMap::new();
        };
        let carried = shown.carried(next);
        let place = |file: usize| carried.get(&file).map(|(place, _)| *place);
        self.collapsed = self
            .collapsed
            .iter()
            .filter_map(|file| place(*file))
            .collect();
        self.unfolded = self
            .unfolded
            .iter()
            .filter_map(|(file, run)| Some((place(*file)?, *run)))
            .collect();
        self.diffs
            .iter()
            .filter_map(|(file, diff)| {
                let (place, same) = carried.get(file)?;
                // One that couldn't be read is tried again.
                (*same && !matches!(**diff, RenderedDiff::Error(_))).then(|| (*place, diff.clone()))
            })
            .collect()
    }

    fn send(&mut self, feedback: Feedback) -> Vec<Effect> {
        let destination = self.destination().wire();
        // The same words to the same place as what failed may have arrived
        // then: under the same ID, they arrive once.
        let id = self
            .failed
            .as_ref()
            .filter(|(failed, _)| failed.feedback == feedback && failed.destination == destination)
            .map_or_else(Uuid::new_v4, |(failed, _)| failed.id);
        self.dispatch(Outgoing {
            id,
            feedback,
            destination,
        })
    }

    fn dispatch(&mut self, outgoing: Outgoing) -> Vec<Effect> {
        self.failed = None;
        self.notice = None;
        self.sending = Some(outgoing.clone());
        vec![Effect::Feedback {
            id: self.id,
            outgoing,
        }]
    }

    pub(super) fn set_candidate(&mut self, candidate: Candidate) {
        if self
            .candidate
            .as_ref()
            .is_none_or(|known| known.description != candidate.description)
        {
            self.description = crate::code_fence::parse(&candidate.description);
            self.sync_fences();
        }
        // An author that can no longer take feedback is not chosen for it.
        if self.destination == Some(Destination::Author)
            && (candidate.author.is_none() || candidate.session_ended)
        {
            self.destination = None;
        }
        self.candidate = Some(candidate);
    }

    /// Takes a page read: the candidate, its newest events and the sessions.
    fn take(&mut self, shown: Shown, local: bool) -> Vec<Effect> {
        let viewed = shown.candidate.last_viewed_ms;
        // A tab not read yet reads the tips along with what it shows.
        self.tips_due |=
            !(matches!(self.commits, Load::Idle) && matches!(self.comparison, Load::Idle));
        let first = self.candidate.is_none() || self.events.is_empty();
        self.set_candidate(shown.candidate);
        if self.sessions != shown.sessions {
            self.sessions = shown.sessions;
            self.sessions_changed = true;
        }
        if first {
            self.earlier = shown.timeline.earlier;
        }
        let first_read = shown
            .timeline
            .events
            .iter()
            .map(|event| event.sequence)
            .min();
        let mut effects = self.merge(shown.timeline.events);
        self.await_starts(first_read);
        self.sync_fences();
        // The user has now seen it as of the read.
        if let Some(through_ms) = shown.timeline.through_ms
            && viewed.is_none_or(|viewed| viewed < through_ms)
        {
            if let Some(candidate) = &mut self.candidate {
                candidate.last_viewed_ms = Some(through_ms.min(candidate.updated_ms));
            }
            effects.push(Effect::MarkViewed {
                id: self.id,
                through_ms,
            });
        }
        effects.extend(self.load_tab(local, false));
        effects
    }

    /// Adds events, by sequence, and asks for the subjects of new commits.
    fn merge(&mut self, events: Vec<Event>) -> Vec<Effect> {
        let mut oids = Vec::new();
        for event in events {
            match &event.kind {
                EventKind::Commit { oid } => {
                    if !self.subjects.contains_key(oid) {
                        oids.push(oid.clone());
                    }
                }
                EventKind::Comment { text, .. } => {
                    self.markdown
                        .entry(event.sequence)
                        .or_insert_with(|| crate::code_fence::parse(text));
                }
                EventKind::Feedback {
                    feedback: Feedback::Comment(text),
                    ..
                } => {
                    self.markdown
                        .entry(event.sequence)
                        .or_insert_with(|| crate::code_fence::parse(text));
                }
                _ => {}
            }
            self.events.insert(event.sequence, event);
        }
        self.settle_arrived();
        match (&self.candidate, oids.is_empty()) {
            (Some(candidate), false) => vec![Effect::Describe {
                project: candidate.project.clone(),
                oids,
            }],
            _ => Vec::new(),
        }
    }

    fn sync_fences(&mut self) {
        self.fences.sync(
            self.theme,
            std::iter::once(&self.description).chain(self.markdown.values()),
        );
    }

    /// Reads what the shown tab needs and has not read since it changed. What
    /// changes during a read is read once that one answers. With nothing to
    /// read, finds out whether the branch moved since.
    /// When `eager` is false (a scheduled page poll), failed Git tab reads
    /// wait for their exponential backoff before retrying.
    fn load_tab(&mut self, local: bool, eager: bool) -> Vec<Effect> {
        let Some(candidate) = &self.candidate else {
            return Vec::new();
        };
        if !local {
            return Vec::new();
        }
        let now = std::time::Instant::now();
        match self.tab {
            PageTab::Conversation => return Vec::new(),
            PageTab::Commits => {
                let due = match &self.commits {
                    Load::Idle => true,
                    Load::Failed(_) => eager || self.commits_retry.ready(now),
                    Load::Loading | Load::Ready(_) => false,
                };
                if (due || self.commits_stale) && !self.commits_reading {
                    self.commits_reading = true;
                    self.commits_stale = false;
                    if eager {
                        self.commits_retry.reset();
                    }
                    if !matches!(self.commits, Load::Ready(_)) {
                        self.commits = Load::Loading;
                    }
                    return vec![Effect::Commits(Box::new(candidate.clone()))];
                }
            }
            PageTab::Files if self.holds_comparison() => {}
            PageTab::Files => {
                let due = match &self.comparison {
                    Load::Idle => true,
                    Load::Failed(_) => eager || self.comparison_retry.ready(now),
                    Load::Loading | Load::Ready(_) => false,
                };
                if (due || self.comparison_stale) && !self.comparison_reading {
                    self.comparison_reading = true;
                    self.comparison_stale = false;
                    if eager {
                        self.comparison_retry.reset();
                    }
                    if !matches!(self.comparison, Load::Ready(_)) {
                        self.comparison = Load::Loading;
                    }
                    let candidate = Box::new(candidate.clone());
                    return vec![if self.branch {
                        Effect::CompareBranch(candidate)
                    } else {
                        Effect::Compare(candidate)
                    }];
                }
            }
        }
        // A tab still being read is held against the tips once it answers.
        let shown = self.commits.ready().is_some() || self.comparison.ready().is_some();
        if self.tips_due
            && shown
            && !(self.tips_reading || self.commits_reading || self.comparison_reading)
            && (eager || self.tips_retry.ready(now))
        {
            self.tips_due = false;
            self.tips_reading = true;
            return vec![Effect::Tips(Box::new(candidate.clone()))];
        }
        Vec::new()
    }

    /// Asks for the next files' diffs, in order, while some are unread.
    fn render_next(&mut self) -> Vec<Effect> {
        if self.rendering {
            return Vec::new();
        }
        let Some(comparison) = self.comparison.ready() else {
            return Vec::new();
        };
        let files: Vec<usize> = (0..comparison.files.len())
            .filter(|file| !self.diffs.contains_key(file))
            .take(git::DIFF_BATCH)
            .collect();
        if files.is_empty() {
            return Vec::new();
        }
        self.rendering = true;
        vec![Effect::Render {
            comparison: comparison.clone(),
            files,
            theme: self.theme,
            ticket: self.render_ticket,
        }]
    }

    /// Drops the rendered diffs and any render in flight, so they are
    /// rendered again.
    fn restart_render(&mut self) {
        self.diffs.clear();
        self.rendering = false;
        self.render_ticket = self.render_ticket.wrapping_add(1);
    }

    /// Whether the answer to the feedback `id` is still to come.
    pub(super) fn awaits(&self, id: Uuid) -> bool {
        self.sending
            .as_ref()
            .is_some_and(|outgoing| outgoing.id == id)
    }

    pub(super) fn is_sending(&self) -> bool {
        self.sending.is_some()
    }

    /// Whether a line comment being written says anything yet.
    fn commenting(&self) -> bool {
        self.editing
            .as_ref()
            .is_some_and(|editing| !editing.content.text().trim().is_empty())
    }

    /// How many inline comments [`Action::SendReview`] would send now: saved
    /// drafts, counting the open line editor as the draft it would become.
    fn review_comment_count(&self) -> usize {
        let count = self.drafts.len();
        let Some(editing) = &self.editing else {
            return count;
        };
        let has_text = !editing.content.text().trim().is_empty();
        let replaces = editing.replaces.is_some_and(|index| index < count);
        match (replaces, has_text) {
            (false, true) => count + 1,
            (true, false) => count - 1,
            (false, false) | (true, true) => count,
        }
    }

    /// What the person wrote and has not sent, with the page left as it is.
    /// A line comment being written counts as the draft it would become.
    pub(super) fn unsent(&self) -> Option<Unsent> {
        let mut drafts = self.drafts.clone();
        if let Some(editing) = &self.editing {
            editing.keep_in(&mut drafts);
        }
        let unsent = Unsent {
            composer: self.composer.text().trim().to_owned(),
            destination: self.destination,
            drafts,
            sending: self.sending.clone(),
            failed: self.failed.clone(),
        };
        (!unsent.composer.is_empty()
            || !unsent.drafts.is_empty()
            || unsent.sending.is_some()
            || unsent.failed.is_some())
        .then_some(unsent)
    }

    /// Drops what the person wrote and has not sent.
    pub(super) fn discard_unsent(&mut self) {
        self.composer = text_editor::Content::new();
        self.drafts.clear();
        self.editing = None;
        self.failed = None;
        self.relines();
    }

    /// Takes what the person wrote and has not sent, as the page is left.
    /// A line comment being written is kept as a draft. Feedback on its way
    /// is kept as such, so its answer still settles it.
    pub(super) fn take_unsent(&mut self) -> Option<Unsent> {
        self.keep_comment();
        let unsent = self.unsent();
        self.drafts.clear();
        self.sending = None;
        self.failed = None;
        unsent
    }

    /// Clears what was sent from where it was written: what was written while
    /// it was on its way stays.
    fn clear_sent(&mut self, feedback: &Feedback) {
        match feedback {
            Feedback::Comment(text) => {
                if self.composer.text().trim() == text.as_str() {
                    self.composer = text_editor::Content::new();
                }
            }
            Feedback::Review(comments) => {
                for comment in comments {
                    if let Some(index) =
                        self.drafts.iter().position(|draft| sent_as(draft, comment))
                    {
                        self.remove_draft(index);
                    }
                }
                self.editing
                    .take_if(|editing| comments.iter().any(|comment| editing.sent_as(comment)));
            }
        }
    }

    /// Settles feedback that failed here once the timeline shows that it
    /// arrived: only its answer was lost, and sent again to someone else, or
    /// in other words, it would arrive twice.
    fn settle_arrived(&mut self) {
        let events = &self.events;
        let arrived = self.failed.take_if(|(outgoing, error)| {
            let unheard = error.as_str() == UNHEARD;
            events.values().any(|event| {
                matches!(&event.kind, EventKind::Feedback { id, delivery, .. }
                    if *id == outgoing.id && has_arrived(delivery, unheard))
            })
        });
        if let Some((outgoing, _)) = arrived {
            self.clear_sent(&outgoing.feedback);
            self.relines();
        }
    }

    /// Restores what was written on this candidate's page before it was
    /// left.
    pub(super) fn restore(&mut self, unsent: Unsent) {
        self.composer = text_editor::Content::with_text(&unsent.composer);
        self.destination = unsent.destination;
        self.drafts = unsent.drafts;
        self.sending = unsent.sending;
        self.failed = unsent.failed;
        self.relines();
    }

    /// Removes a draft, keeping the one being edited pointed at.
    fn remove_draft(&mut self, index: usize) {
        self.drafts.remove(index);
        if let Some(editing) = &mut self.editing {
            editing.replaces = match editing.replaces {
                Some(replaces) if replaces == index => None,
                Some(replaces) if replaces > index => Some(replaces - 1),
                other => other,
            };
        }
    }

    /// Lists the Files tab's lines again: each file's header, then its rows
    /// with unchanged runs folded to the lines beside each change, and the
    /// comments drafted on them.
    fn relines(&mut self) {
        self.lines = self.lines_now();
    }

    fn lines_now(&self) -> Vec<Line> {
        let mut lines = Vec::new();
        let mut drafts: HashMap<(&std::path::Path, u32), Vec<usize>> = HashMap::new();
        for (index, draft) in self.drafts.iter().enumerate() {
            drafts
                .entry((draft.file.as_path(), draft.line))
                .or_default()
                .push(index);
        }
        let mut rows = Rows {
            lines: &mut lines,
            drafts: &drafts,
            editing: self
                .editing
                .as_ref()
                .map(|editing| (editing.file.as_path(), editing.line, editing.replaces)),
            placed: HashSet::new(),
            editor_placed: false,
        };
        // With no changes to show, the comments still list.
        let files = self
            .comparison
            .ready()
            .map_or(&[][..], |comparison| comparison.files.as_slice());
        for (file, entry) in files.iter().enumerate() {
            rows.lines.push(Line::File(file));
            if self.collapsed.contains(&file) {
                continue;
            }
            let model = match self.diffs.get(&file).map(Arc::as_ref) {
                Some(RenderedDiff::Text { model, .. }) => model,
                _ => {
                    rows.lines.push(Line::Note(file));
                    continue;
                }
            };
            let path = entry.path.as_path();
            let runs = &model.unchanged[0];
            let mut run = 0;
            let mut row = 0;
            while row < model.inline_rows.len() {
                // A fold stands for the middle of an unchanged run longer
                // than the context kept at its ends.
                if let Some(range) = runs.get(run)
                    && range.start == row
                {
                    let keep_start = if range.start == 0 { 0 } else { CONTEXT };
                    let keep_end = if range.end == model.inline_rows.len() {
                        0
                    } else {
                        CONTEXT
                    };
                    let length = range.end - range.start;
                    run += 1;
                    if length > keep_start + keep_end + 1
                        && !self.unfolded.contains(&(file, run - 1))
                    {
                        for kept in range.start..range.start + keep_start {
                            rows.push(file, kept, model, path);
                        }
                        rows.lines.push(Line::Fold {
                            file,
                            run: run - 1,
                            hidden: length - keep_start - keep_end,
                        });
                        for kept in range.end - keep_end..range.end {
                            rows.push(file, kept, model, path);
                        }
                        row = range.end;
                        continue;
                    }
                }
                rows.push(file, row, model, path);
                row += 1;
            }
        }
        // Comments on lines the diff doesn't show still list, at the end,
        // and so does the one being written.
        let Rows {
            placed,
            editor_placed,
            ..
        } = rows;
        let replaces = self.editing.as_ref().and_then(|editing| editing.replaces);
        for index in 0..self.drafts.len() {
            if !placed.contains(&index) && replaces != Some(index) {
                lines.push(Line::Draft(index));
            }
        }
        if self.editing.is_some() && !editor_placed {
            lines.push(Line::Editor);
        }
        lines
    }
}

/// The Files tab's lines as they are listed.
struct Rows<'a, 'b> {
    lines: &'a mut Vec<Line>,
    drafts: &'a HashMap<(&'b std::path::Path, u32), Vec<usize>>,
    /// The line being commented on: its file, line and the draft it edits.
    editing: Option<(&'b std::path::Path, u32, Option<usize>)>,
    /// The drafts listed beside their lines.
    placed: HashSet<usize>,
    /// Whether the editor is listed beside its line.
    editor_placed: bool,
}

impl Rows<'_, '_> {
    /// A diff row, then the comments drafted on its line.
    fn push(
        &mut self,
        file: usize,
        row: usize,
        model: &crate::diff_view::DiffModel,
        path: &std::path::Path,
    ) {
        self.lines.push(Line::Row { file, row });
        let diff_row = &model.inline_rows[row];
        let Some(line) = diff_row.new_line else {
            return;
        };
        if diff_row.kind == DiffRowKind::Deletion {
            return;
        }
        let replaces = self.editing.and_then(|(_, _, replaces)| replaces);
        for index in self.drafts.get(&(path, line)).into_iter().flatten() {
            if replaces == Some(*index) {
                continue;
            }
            self.placed.insert(*index);
            self.lines.push(Line::Draft(*index));
        }
        if self
            .editing
            .is_some_and(|(editing, at, _)| editing == path && at == line)
        {
            self.editor_placed = true;
            self.lines.push(Line::Editor);
        }
    }
}

#[cfg(any(test, feature = "test-support"))]
impl Page {
    pub fn composer_text(&self) -> String {
        self.composer.text()
    }

    pub fn sending(&self) -> Option<&Outgoing> {
        self.sending.as_ref()
    }
}

#[cfg(test)]
impl Page {
    /// Whether a read of the candidate is in flight.
    pub(super) fn reading(&self) -> bool {
        self.read.reading()
    }

    pub(super) fn drafts(&self) -> &[Draft] {
        &self.drafts
    }

    pub(super) fn events(&self) -> impl Iterator<Item = &Event> {
        self.events.values()
    }
}

#[cfg(test)]
mod tests;
