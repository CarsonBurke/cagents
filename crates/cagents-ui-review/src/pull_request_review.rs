//! One pull request under review: the files it changes, which of them the
//! viewer has already looked at, and the fetched Git range each diff renders
//! from.
//!
//! Both shells mount this. The cagents pull request card puts the file list
//! beside a standalone repository runtime; ceditor puts it in the sidebar next
//! to the tab's runtime. Neither knows how a viewed mark reaches GitHub or how
//! a pull request's objects reach the local repository: they hand the
//! [`State`] a target, forward its actions, and drain the [`Effect`]s it asks
//! them to carry out.

use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use cosmic::{
    Element,
    iced::{self, Alignment, Length, Padding},
    widget::{self, button},
};
use iced_accessibility::accesskit::Live;
use url::Url;

#[cfg(any(test, feature = "test-support"))]
use crate::repository::RepositoryService;
use crate::{
    design::{self, ROW_ICON_SIZE, list, space},
    github::{
        FileViewedState, GitHubRepoKey, GitHubReviewApi, PullRequest, PullRequestFiles,
        PullRequestKey, PullRequestPage, ReviewContext, ReviewMutationOutcome,
    },
    interaction::{
        RowKind, RowMark, focus_row, keyboard_list, mark_hash, marked_control, retain_row_focus,
        row_content,
    },
    question::Question,
    repository::{
        CancellationToken, ChangeKind, DiffBasis, DiffEntry, Oid, PullRequestFetch,
        PullRequestRange, RepoPath, RepositoryError, ValidatedBranchName, build_change_tree,
        line_change_counts,
    },
    sidebar::{
        CheckStatus, FileListMode, WorktreePullRequestState, is_folded, pinning_row_style,
        sidebar_button_style, toggle_folded,
    },
    ui_controls::{
        CheckState, Holds, Icon, among_rows, field, file_line, icon_button, leading, row_button,
    },
};

type ActionTask = iced::Task<Action>;

/// The Git a review reads and fetches with: this computer's, or a device
/// window's device's, as `cagents_source_control::window_review` picks.
pub type ReviewGit = Arc<dyn crate::repository::PullRequestGit>;

/// The dismissal and the committing action of a question a pane asks. One
/// pane asks one question at a time in each place, and every pane has its
/// own, so focusing one never reaches another pane's.
struct QuestionIds {
    dismiss: widget::Id,
    confirm: widget::Id,
    /// The controls that ask, where the keyboard returns on dismissal.
    discard_in_review: widget::Id,
    discard_in_composer: widget::Id,
    /// The comment being written beside the code.
    composer: widget::Id,
    /// All of that comment's box, with its buttons.
    composer_box: widget::Id,
    composer_buttons: widget::Id,
    /// What begins a comment on the whole file.
    comment_on_file: widget::Id,
    /// The review popover's summary, and what submits it.
    summary: widget::Id,
    submit: widget::Id,
    /// Review / Finish review, which opens the review popover.
    review: widget::Id,
    /// That popover, where the keyboard goes with it.
    review_popup: widget::Id,
    /// What scrolls in it.
    review_scroll: widget::Id,
    /// The existing-checkout offer's answers, asked beneath the summary
    /// while the review popover may ask its own.
    offer_dismiss: widget::Id,
    offer_confirm: widget::Id,
    /// The header's menu, whose Check out pull request asks for that offer,
    /// and what the menu shows.
    more: widget::Id,
    more_content: widget::Id,
}

impl Default for QuestionIds {
    fn default() -> Self {
        Self {
            dismiss: widget::Id::unique(),
            confirm: widget::Id::unique(),
            discard_in_review: widget::Id::unique(),
            discard_in_composer: widget::Id::unique(),
            composer: widget::Id::unique(),
            composer_box: widget::Id::unique(),
            composer_buttons: widget::Id::unique(),
            comment_on_file: widget::Id::unique(),
            summary: widget::Id::unique(),
            submit: widget::Id::unique(),
            review: widget::Id::unique(),
            review_popup: widget::Id::unique(),
            review_scroll: widget::Id::unique(),
            offer_dismiss: widget::Id::unique(),
            offer_confirm: widget::Id::unique(),
            more: widget::Id::unique(),
            more_content: widget::Id::unique(),
        }
    }
}

pub use cagents::pull_request_checkout as checkout;
pub use cagents::review_cache as cache;
pub use checkout::CheckoutTarget;
pub use description::Page;
pub mod activity;
mod cache_saves;
pub mod checkout_ui;
mod description;
pub mod discussion;
pub mod discussion_ui;
pub mod file_pages;
pub mod issues;
mod lost_answer;
mod merging;
mod more_menu;
mod page_header;
mod quotation;
pub mod request_ui;
mod stewarding;
mod triage;
mod viewed;
pub use triage::{Answering, Triage};
pub use viewed::ShownPart;

/// How often an open review, and the browser's lists, are read while on
/// screen in the focused window, through the host's shared GitHub pacing.
const REVIEW_REFRESH_INTERVAL: Duration = Duration::from_secs(30);

/// When a review's read counts as hung. It fetches the pull request's commits
/// as well as asking GitHub, which in a large repository or over a slow
/// connection takes longer than [`crate::live_read::ABANDON_AFTER`]. The
/// fetch ends itself after four minutes here and two on a device, and every
/// other command after two, so this mostly catches a read that never comes
/// back.
const REVIEW_LOAD_LIMIT: Duration = Duration::from_secs(5 * 60);

/// How many lines a pull request title may wrap to before it is elided.
const SUMMARY_TITLE_LINES: usize = 3;

/// The pull request a shell asked to review, and where its objects go.
///
/// The `PullRequest` inside is the row the user clicked. Its head may already
/// be stale by the time the review loads; the load re-reads the head from
/// GitHub and fetches that, so the range always matches what GitHub's viewed
/// marks describe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewTarget {
    pub repository: GitHubRepoKey,
    pub worktree: PathBuf,
    pub pull_request: Arc<PullRequest>,
}

/// Why a file isn't marked while the viewer shows another, or an earlier
/// version of it.
const NOT_UNDER_REVIEW: &str =
    "What’s on screen isn’t what’s under review. Choose a file to go back to it.";
/// The same while the viewer shows no file.
const NO_FILE_OPEN: &str = "No file is open. Choose the one to mark viewed.";
/// Why a file isn't opened over one with edits that aren't saved.
const UNSAVED_EDITS: &str =
    "The open file has unsaved edits. Save or discard them, then try again.";
/// The same while they are being saved.
const EDITS_SAVING: &str =
    "The open file’s edits are still being saved. Try again once that’s done.";
/// The same while the disk hasn't confirmed the last save, which discarding
/// the edits doesn't settle.
const SAVE_UNCONFIRMED: &str = "The open file’s last save isn’t confirmed. Choose Retry save or Reload in the file, then try again.";

/// Why nothing opens over the file `runtime` shows, while something keeps it.
fn kept_open(runtime: &crate::repository_widget::RepositoryRuntime) -> Option<&'static str> {
    if !runtime.blocks_navigation() {
        None
    } else if runtime.is_saving() {
        Some(EDITS_SAVING)
    } else if runtime.has_durability_warning() {
        Some(SAVE_UNCONFIRMED)
    } else {
        Some(UNSAVED_EDITS)
    }
}

/// Why the pull request can't be checked out while it is read.
const CHECKOUT_WAITS: &str = "The pull request is still being read. Check it out once that’s done.";

/// What a notice that background reads leave in place is about.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Pressed {
    /// Check out pull request.
    Checkout,
    /// A change to its place in the steward queue.
    Steward,
    /// Marking this file viewed, or not viewed.
    Mark(RepoPath, bool),
    /// The viewed marks of several files.
    Marks,
}

/// Whether a file's local viewed mark matches GitHub's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewedSync {
    /// This file's remote viewed state has not been fetched.
    Unknown,
    /// GitHub's list of the pull request's files, read to its end, doesn't
    /// have this one, so it can't be marked there.
    Unlisted,
    /// GitHub agrees with the mark shown.
    Settled,
    /// A mutation is in flight. The mark shown is the one last asked for,
    /// which is sent once GitHub answers if it isn't what is on its way.
    Pending,
    /// The mutation's outcome could not be read. The mark shown is what was
    /// asked for; the next refresh reconciles it.
    Unverified,
}

/// One changed file with its review bookkeeping.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewFile {
    pub entry: DiffEntry,
    pub viewed: bool,
    pub sync: ViewedSync,
}

impl ReviewFile {
    /// Whether the file is still to be marked viewed, or may be once its mark
    /// is read.
    fn is_to_view(&self) -> bool {
        !self.viewed && self.sync != ViewedSync::Unlisted
    }
}

/// Everything one load produces, so a stale load can be dropped whole.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Loaded {
    pub pull_request: PullRequest,
    pub context: ReviewContext,
    pub files: PullRequestFiles,
    pub next_file_cursor: Option<String>,
    pub range: PullRequestRange,
    pub entries: Vec<DiffEntry>,
    /// A cheap unchanged refresh can leave the already loaded conversation intact.
    pub discussion_stamp: Option<String>,
    /// Whether it can be merged and what stands against that, if GitHub said.
    pub merging: Option<crate::github::merging::Standing>,
    /// Whose credentials read `pull_request`, when known and unchanged across
    /// the load. `None` for remote devices and credential switches.
    pub reader: Option<u64>,
}

/// The state of the load that owns the file list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoadState {
    /// Nothing is being reviewed.
    Idle,
    /// The first load for the target; no files are known yet.
    Loading,
    Ready,
    Failed(String),
}

/// What a viewed mutation reported, reduced to what the pane needs to know.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ViewedOutcome {
    Applied,
    /// GitHub refused; the local mark reverts.
    NotApplied(String),
    /// The answer was lost; the local mark stands until a refresh.
    Unknown(String),
}

/// What a viewed change across several files couldn't do, kept apart by
/// kind: a refused mark reverted, an unconfirmed one may have landed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ViewedShortfall {
    refused: usize,
    unconfirmed: usize,
    refused_reason: Option<String>,
    unconfirmed_reason: Option<String>,
}

impl ViewedShortfall {
    fn record(&mut self, outcome: &ViewedOutcome) {
        match outcome {
            ViewedOutcome::Applied => {}
            ViewedOutcome::NotApplied(reason) => {
                self.refused += 1;
                self.refused_reason.get_or_insert_with(|| reason.clone());
            }
            ViewedOutcome::Unknown(reason) => {
                self.unconfirmed += 1;
                self.unconfirmed_reason
                    .get_or_insert_with(|| reason.clone());
            }
        }
    }

    fn is_empty(&self) -> bool {
        self.refused == 0 && self.unconfirmed == 0
    }

    fn summary(&self, total: usize) -> String {
        let mut sentences = Vec::new();
        if self.refused > 0 {
            sentences.push(format!(
                "{} of {total} files could not be marked. {}",
                self.refused,
                self.refused_reason.as_deref().unwrap_or_default()
            ));
        }
        if self.unconfirmed > 0 {
            sentences.push(format!(
                "{} of {total} marks could not be confirmed yet and are checked again shortly. {}",
                self.unconfirmed,
                self.unconfirmed_reason.as_deref().unwrap_or_default()
            ));
        }
        sentences.join(" ").trim_end().to_owned()
    }
}

#[derive(Debug, Clone)]
pub enum Action {
    BrowserViewport {
        offset: f32,
        height: f32,
    },
    FilePage(file_pages::PageAction),
    BrowserFenced {
        generation: u64,
        action: Box<Action>,
    },
    Fenced {
        generation: u64,
        authority_revision: u64,
        action: Box<Action>,
    },
    Discussion(discussion_ui::Action),
    Activity(activity::Action),
    Issues(issues::Action),
    SetSource(Option<ReviewSource>),
    Cached {
        generation: u64,
        result: Result<Option<Arc<cache::Snapshot>>, String>,
    },
    CacheSaved {
        generation: u64,
        order: u64,
        draft_version: Option<String>,
        /// Whether the change to the drafts was kept.
        result: Result<bool, String>,
    },
    RetryCacheSave,
    /// A shell without its own list asks it to (re)load.
    LoadList,
    LoadMore,
    BrowserQuery(String),
    BrowserSearch(String),
    BrowserFocused,
    /// A displayed pull request's confirmation reached its deadline.
    BrowserLapsed(u64),
    BrowserFilterIndex(usize),
    ListLoaded {
        generation: u64,
        reader: Option<u64>,
        result: Result<PullRequestPage, String>,
    },
    /// A list row was chosen by number; the shell resolves it to a target,
    /// because only the shell knows the repository and worktree.
    Select(u64),
    OpenNumber(u64),
    /// Repeats the browser reads that failed, and only those.
    RetryBrowser,
    TargetLoaded {
        generation: u64,
        number: u64,
        result: Result<ReviewTarget, String>,
    },
    Open(ReviewTarget),
    Loaded {
        generation: u64,
        load: u64,
        result: Result<Arc<Loaded>, String>,
    },
    /// How the version under review compares with one `seen` before, if Git
    /// could tell.
    Compared {
        comparisons: u64,
        seen: viewed::Version,
        compared: Option<Arc<viewed::Compared>>,
    },
    /// The selected file has waited long enough for GitHub's mark on it.
    MarkOverdue(u64),
    Refresh,
    RefreshIfDue(Instant),
    /// Marks the pane owed past monotonic-clock sleep or disconnect recovery
    /// and refreshes immediately if the host's GitHub budget admits it.
    CatchUp,
    /// Back to the list, forgetting the target.
    Close,
    /// Shows what a pull request does rather than one of its files. This and
    /// the two after it may follow an open at once: they apply once the
    /// review has loaded, and only to the pull request with that number.
    ShowDescription(u64),
    /// Shows another page of the open pull request.
    ShowPage(u64, Page),
    /// Shows a pull request's changes: the open file while it isn't viewed,
    /// or else the first that isn't.
    ReviewChanges(u64),
    /// Shows the file a pull request's review was left on.
    ResumeReview(u64),
    Description(crate::github_markdown::Action),
    /// Asks about merging the open pull request.
    Merge(crate::github::merging::Asked),
    /// Opens or closes the header's menu.
    MoreMenu(bool),
    /// Escape closed that menu: focus goes back to what opened it.
    DismissMoreMenu(widget::Id),
    Steward(crate::steward_ui::Command),
    /// Opens every section of a description, or folds them.
    SetDescriptionsOpen(bool),
    SelectFile(RepoPath),
    ToggleDirectory(RepoPath),
    NextFile,
    PreviousFile,
    NextUnviewed,
    NextChange,
    PreviousChange,
    SetFileListMode(FileListMode),
    ToggleHideViewed,
    ToggleViewed(RepoPath),
    SetDirectoryViewed {
        directory: RepoPath,
        viewed: bool,
    },
    /// Marks the selected file viewed and moves to the next one that isn't.
    MarkViewedAndAdvance,
    /// Shows all of a file's changes, or only those since it was viewed.
    ShowWhole {
        path: RepoPath,
        whole: bool,
    },
    ViewedApplied {
        sending: u64,
        /// The pull request the marks are on, which may have been left.
        number: u64,
        results: Vec<(RepoPath, bool, ViewedOutcome)>,
    },
    ViewedBatchSummary {
        sending: u64,
        number: u64,
        shortfall: ViewedShortfall,
        total: usize,
    },
    OpenUrl(Url),
    Checkout,
    ExistingCheckout(checkout_ui::Action),
    DismissNotice,
}

impl Action {
    /// Completions are fenced by generation and change nothing a modal
    /// protects, so they may land while one is open.
    pub fn allowed_while_modal(&self) -> bool {
        matches!(
            self,
            Self::ExistingCheckout(checkout_ui::Action::Finished { .. })
                | Self::FilePage(file_pages::PageAction::Loaded { .. })
                | Self::Loaded { .. }
                | Self::Compared { .. }
                | Self::MarkOverdue(_)
                | Self::ListLoaded { .. }
                | Self::BrowserLapsed(_)
                | Self::TargetLoaded { .. }
                | Self::Cached { .. }
                | Self::CacheSaved { .. }
                | Self::ViewedApplied { .. }
                | Self::ViewedBatchSummary { .. }
                | Self::Discussion(
                    discussion_ui::Action::Loaded { .. }
                        | discussion_ui::Action::Finished { .. }
                        | discussion_ui::Action::Found { .. }
                        | discussion_ui::Action::Reanchored { .. }
                )
        ) || matches!(self, Self::Description(action) if action.is_completion())
            || matches!(self, Self::Activity(action) if action.is_completion())
            || matches!(self, Self::Issues(action) if action.is_completion())
    }
}

/// Where a step through the list goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// To this pull request.
    Open(u64),
    /// Past the last one loaded, with more to come.
    More,
    /// Past the first or the last.
    End,
    /// Nowhere: nothing is listed.
    Empty,
}

/// Work the shell carries out on the state's behalf.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    OpenFile {
        path: RepoPath,
        old_path: Option<RepoPath>,
        basis: DiffBasis,
    },
    /// The selected file is gone from the range, so the viewer should show
    /// nothing rather than a stale diff.
    CloseFile,
    NextChange,
    PreviousChange,
    OpenUrl(Url),
    /// The page on GitHub of what is open here, which opens there.
    OpenPage(Url),
    Checkout(CheckoutTarget),
    OpenCheckout(PathBuf),
    /// Which pull request is under review changed; `None` after `Close`.
    SelectionChanged(Option<u64>),
    /// A discussion of the whole file opened above the first diff row, so
    /// the diff scrolls back to it.
    RevealFileDiscussion,
    /// A discussion of this line of the new version opened, so the diff
    /// scrolls to it, once there is one.
    RevealLineDiscussion {
        side: crate::github::ReviewDiffSide,
        line: u32,
    },
    /// A discussion is open beneath a line, by its number on `side`, so the
    /// diff scrolls there and draws it.
    RevealLine {
        side: crate::github::ReviewDiffSide,
        line: u64,
    },
    /// What the person was writing in has closed. The keyboard goes to the
    /// control that opened it, to the diff while there is none, or to Review
    /// where no diff is on screen, unless it has gone somewhere else by then.
    ReturnKeyboard(Option<widget::Id>),
    /// An answer from GitHub took away the control the person had pressed. The
    /// keyboard goes to this one, or to the diff while there is none, if nothing
    /// has it. The person may be reading something else by now, so nothing
    /// scrolls.
    CatchKeyboard(Option<widget::Id>),
    /// Descriptions are to be shown with every section open, or folded, from
    /// now on.
    DescriptionsOpen(bool),
    /// Ask the person about merging it.
    Merge(crate::github::merging::Asked),
    /// Change the steward queue, or open the agent that works on it.
    Steward(crate::steward_ui::Command),
    /// Put what the person wrote about it in an agent's chat.
    AskAgent(AgentAsk),
    /// The same of an issue, answered with [`issues::Action::HandedOver`].
    AskAboutIssue(IssueAsk),
    /// Put this quote of the open pull request in an agent's chat.
    AskAbout(String),
    /// Go through the list the pull request was opened from.
    Triage(Triage),
    /// Say that something the person asked for was refused, where nothing in
    /// the review may show it.
    Refused(String),
}

impl Effect {
    /// Whether it shows a file.
    fn opens(&self) -> bool {
        matches!(self, Self::OpenFile { .. })
    }

    /// Whether it scrolls the file on screen, to a discussion or a line.
    fn scrolls(&self) -> bool {
        matches!(
            self,
            Self::RevealFileDiscussion
                | Self::RevealLineDiscussion { .. }
                | Self::RevealLine { .. }
        )
    }
}

/// What a person has to say to an agent about a pull request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentAsk {
    pub target: ReviewTarget,
    /// Their own words, which may be none.
    pub text: String,
}

/// What a person has to say to an agent about an issue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IssueAsk {
    pub repository: GitHubRepoKey,
    pub number: u64,
    /// The issue's address, as [`PullRequestKey::issue_url`] writes it.
    pub url: String,
    /// The project's checkout, where a chat about it works.
    pub worktree: PathBuf,
    /// Their own words, which may be none.
    pub text: String,
}

/// One row of the rendered tree: a directory or a file.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Row {
    path: RepoPath,
    /// The last of the folders that share the row; see
    /// [`crate::repository::FileTreeEntry`].
    innermost: RepoPath,
    depth: usize,
    label: Box<str>,
    /// Index into [`State::files`] for a file row; `None` for a directory.
    file: Option<usize>,
}

/// The list a shell without a project sidebar browses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ListState {
    Idle,
    Loading,
    Ready(Vec<ListedPullRequest>),
    Failed(String),
}

pub use crate::pull_request_observations::ListedPullRequest;

/// Open pull requests GitHub matched for one browser query. Kept apart from
/// the open list, so a search adds rows without discarding loaded depth.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RepositorySearch {
    query: String,
    rows: Vec<ListedPullRequest>,
    cursor: Option<String>,
}

/// One stream of browser requests: the open list, or the repository search.
/// Each has its own cancellation and error, so neither interrupts the other.
const TIMED_OUT: &str = "Timed out waiting for GitHub to answer.";

#[derive(Debug, Default)]
struct BrowserRequest {
    /// The browser generation the in-flight answer carries.
    generation: u64,
    cancellation: CancellationToken,
    loading: bool,
    appending: bool,
    error: Option<String>,
    /// Whether `error` says GitHub's pacing holds the read, which nothing
    /// pressed here can hurry; the cadence reads it once that lifts.
    paused: bool,
    last_refresh: Option<Instant>,
    /// Monotonic start instant of the in-flight request, used to abandon hung
    /// reads after [`crate::live_read::ABANDON_AFTER`].
    started_instant: Option<Instant>,
    /// Local wall-clock timestamp (Unix ms) of the last successful read.
    read_ms: Option<u64>,
    /// True after wake, reconnect, or a rate-limited read so the pane refreshes
    /// as soon as the host's GitHub budget permits without waiting a full
    /// monotonic cadence.
    catch_up_owed: bool,
    /// Stable monotonic instant captured when `catch_up_owed` was armed so
    /// unrelated updates keep the same one-shot subscription identity.
    catch_up_due: Option<Instant>,
    /// The start time of the request that may confirm its returned rows.
    started_at: u64,
    /// What the in-flight request searches for; empty for the open list.
    query: String,
}

impl BrowserRequest {
    /// Starts a request as `generation`, abandoning any still in flight.
    fn start(&mut self, generation: u64, append: bool, query: String) -> CancellationToken {
        let now = Instant::now();
        self.cancellation.cancel();
        self.cancellation = CancellationToken::new();
        self.generation = generation;
        self.loading = true;
        self.appending = append;
        if self.paused {
            self.error = None;
        }
        self.paused = false;
        self.last_refresh = Some(now);
        self.started_instant = Some(now);
        self.catch_up_owed = false;
        self.catch_up_due = None;
        self.started_at = browser_unix_ms();
        self.query = query;
        self.cancellation.clone()
    }

    /// Abandons the request in flight; its answer will be ignored.
    fn cancel(&mut self) {
        self.cancellation.cancel();
        self.loading = false;
        self.started_instant = None;
        self.catch_up_owed = false;
        self.catch_up_due = None;
    }

    fn arm_catch_up(&mut self, now: Instant) {
        self.catch_up_owed = true;
        self.catch_up_due.get_or_insert(now);
    }

    /// Abandons a hung in-flight request after [`crate::live_read::ABANDON_AFTER`].
    fn abandon_if_stuck(&mut self, now: Instant) -> bool {
        if self.loading
            && self.started_instant.is_some_and(|at| {
                now.saturating_duration_since(at) >= crate::live_read::ABANDON_AFTER
            })
        {
            self.cancel();
            self.last_refresh = Some(now);
            self.error = Some(TIMED_OUT.into());
            self.paused = false;
            true
        } else {
            false
        }
    }

    /// Whether `generation` answers the request in flight.
    fn answers(&self, generation: u64) -> bool {
        self.loading && self.generation == generation
    }

    /// Whether the next page is on its way.
    fn is_appending(&self) -> bool {
        self.loading && self.appending
    }

    fn due(&self, now: Instant) -> bool {
        !self.loading
            && (self.catch_up_owed
                || self.last_refresh.is_none_or(|last| {
                    now.saturating_duration_since(last) >= REVIEW_REFRESH_INTERVAL
                }))
    }

    /// Exact next wake instant: abandonment deadline while loading, stable
    /// catch-up instant when owed, or cadence deadline when idle.
    fn next_due(&self, host_ready: Option<Instant>) -> Option<Instant> {
        if self.loading {
            return self
                .started_instant
                .map(|at| at + crate::live_read::ABANDON_AFTER);
        }
        let base = if self.catch_up_owed {
            self.catch_up_due
        } else {
            self.last_refresh.map(|last| last + REVIEW_REFRESH_INTERVAL)
        }?;
        Some(host_ready.map_or(base, |ready| base.max(ready)))
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum BrowserFilter {
    #[default]
    All,
    Drafts,
    Ready,
    Passing,
    Failing,
    NeedsReview,
    ReRequested,
}

impl BrowserFilter {
    const ALL: [Self; 7] = [
        Self::All,
        Self::Drafts,
        Self::Ready,
        Self::Passing,
        Self::Failing,
        Self::NeedsReview,
        Self::ReRequested,
    ];
    fn matches(
        self,
        pull_request: &PullRequest,
        checks_confirmed: bool,
        request: Option<&crate::github::review_requests::scan::Requested>,
    ) -> bool {
        match self {
            Self::All => true,
            Self::Drafts => pull_request.is_draft,
            Self::Ready => !pull_request.is_draft,
            Self::Passing => {
                checks_confirmed && CheckStatus::of(pull_request) == CheckStatus::Passing
            }
            Self::Failing => {
                checks_confirmed && CheckStatus::of(pull_request) == CheckStatus::Failing
            }
            Self::NeedsReview => request.is_some(),
            Self::ReRequested => request.is_some_and(|request| {
                request.history == crate::github::review_requests::scan::History::ReRequested
            }),
        }
    }
}

impl std::fmt::Display for BrowserFilter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_ref())
    }
}

impl AsRef<str> for BrowserFilter {
    fn as_ref(&self) -> &str {
        match self {
            Self::All => "All open",
            Self::Drafts => "Drafts",
            Self::Ready => "Ready for review",
            Self::Passing => "Checks passing",
            Self::Failing => "Checks failing",
            Self::NeedsReview => "Needs your review",
            Self::ReRequested => "Review re-requested",
        }
    }
}

/// Where a shell's list and reviews come from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewSource {
    pub repository: GitHubRepoKey,
    pub worktree: PathBuf,
}

impl ReviewSource {
    /// Local remote identity is sufficient for cached reads. Mutation authority
    /// still comes from the freshly verified review context.
    pub fn from_remotes(
        worktree: &Path,
        remotes: &[crate::repository::RemoteRecord],
    ) -> Option<Self> {
        let keys = remotes
            .iter()
            .filter_map(|remote| crate::github::remote_repository_key(remote.fetch_url.as_deref()?))
            .collect::<Vec<_>>();
        let repository = keys
            .iter()
            .find(|key| {
                crate::github::remote_for_repository(remotes, key).as_deref() == Some("origin")
            })
            .or_else(|| keys.first())?
            .clone();
        Some(Self {
            repository,
            worktree: worktree.to_path_buf(),
        })
    }
}

/// Why a pane with no repository to read lists no pull requests, when
/// nothing more specific is known.
const NO_SOURCE: &str = "Open a project with a GitHub remote to browse pull requests.";

pub struct State {
    unavailable_reason: Option<String>,
    /// Where the pull requests can still be seen while the pane can't list
    /// them: their page on GitHub.
    unavailable_link: Option<Url>,
    discussion: discussion_ui::DiscussionState,
    existing_checkout: checkout_ui::Confirmation,
    /// Whether the shell merges pull requests, so the review offers it.
    merges: bool,
    /// Whether the shell has chats to ask an agent in about part of a pull
    /// request.
    agents: bool,
    /// The steward queue, where the shell has one.
    steward: crate::steward_ui::Shared,
    /// The review whose header's menu is open, by its generation, so that
    /// turning to another pull request closes it.
    more_menu: Option<u64>,
    /// What was last asked of the steward queue here.
    steward_asked: Option<crate::steward_ui::Command>,
    parked_discussions: Vec<(ReviewTarget, discussion_ui::DiscussionState)>,
    api: Arc<dyn GitHubReviewApi>,
    cache: Option<Arc<dyn cache::Store>>,
    /// Anything the cache holds changed since it was last to be saved.
    cache_dirty: bool,
    /// The same of nothing but what is written here.
    drafts_dirty: bool,
    saves: cache_saves::Saves,
    /// The review as it was last to be saved, for the next save when only the
    /// draft changed. Kept while there is one.
    saved_review: Option<Arc<cache::Snapshot>>,
    cache_order: u64,
    cache_owner: String,
    /// Why the draft couldn't be saved, until a later save succeeds or is
    /// tried.
    cache_save_error: Option<String>,
    cache_loading: bool,
    cached_viewer: Option<String>,
    restore_selection: Option<RepoPath>,
    /// What the review goes on to by itself, until it has or the person goes
    /// elsewhere.
    landing: Option<description::Landing>,
    /// The description, in shells that show one while no file is open.
    description: Option<description::Description>,
    /// What its other pages show.
    activity: activity::Activity,
    /// The repository's issues, which the pane can list instead.
    issues: issues::Issues,
    git: ReviewGit,
    /// Set by shells that list through this state rather than their own.
    source: Option<ReviewSource>,
    list: ListState,
    /// Advances whenever a browser request starts: answers carry it, and row
    /// actions are fenced by it.
    browser_generation: u64,
    list_cursor: Option<String>,
    list_request: BrowserRequest,
    search: Option<RepositorySearch>,
    search_request: BrowserRequest,
    /// The pull request being looked up by its number, until it opens.
    opening: Option<u64>,
    /// The pull request opening by number couldn't be read, and why.
    open_error: Option<(u64, String)>,
    browser_query: String,
    browser_keys: BTreeMap<u64, (String, String)>,
    /// Where the list of pull requests is scrolled, and how tall its view.
    browser_viewport: crate::interaction::ListScroll,
    browser_scroll_id: widget::Id,
    /// What this pane's lists are named after, if it is the same one in every
    /// process; see [`Self::name_lists_after_pane`].
    lists_of: Option<String>,
    /// The pull request opened last, whose place in the list the reader keeps
    /// after it is closed, couldn't be read, or left the list.
    last_opened: Option<u64>,
    browser_filter: BrowserFilter,
    browser_held_at: u64,
    browser_lapse: Option<(u64, iced::task::Handle)>,
    pull_requests: Arc<crate::pull_request_observations::Observations>,
    observed_reads: Vec<(Arc<PullRequest>, Option<crate::work::Read>)>,
    requests: request_ui::State,
    target: Option<ReviewTarget>,
    /// Bumped on every `Open` and `Close`: results from another target are
    /// dropped whatever they carried.
    generation: u64,
    /// Bumped per load within a target, so a refresh supersedes the load
    /// before it without invalidating viewed mutations in flight.
    load_generation: u64,
    last_refresh: Option<Instant>,
    /// Monotonic start instant of the in-flight review load, used to abandon
    /// hung loads after [`REVIEW_LOAD_LIMIT`].
    load_started: Option<Instant>,
    /// When the review on show was asked for, by the clock on the wall. What
    /// was pushed later may not be in it.
    shown_as_of_ms: Option<u64>,
    load_asked_ms: u64,
    /// Local wall-clock timestamp (Unix ms) of the last successful review load.
    review_read_ms: Option<u64>,
    /// True after wake, reconnect, or a rate-limited load so an open review
    /// resumes as soon as the host's GitHub budget permits.
    review_catch_up_owed: bool,
    /// Stable monotonic instant captured when `review_catch_up_owed` was armed.
    review_catch_up_due: Option<Instant>,
    /// Cached translation of `api.polling_ready_at(host)` (`(host, wall_sec, instant)`)
    /// so repeated update ticks preserve one-shot subscription identity.
    host_ready_cache: Option<(String, u64, Instant)>,
    cancellation: CancellationToken,
    /// The open review's viewed marks that are on their way to GitHub.
    viewed: viewed::Sending,
    /// Those of reviews left before GitHub answered.
    left_viewed: Vec<viewed::Left>,
    /// Marks GitHub answered for since the running read started, which may
    /// not have them yet. They hold until a read started later.
    viewed_after_load: BTreeMap<RepoPath, (bool, ViewedSync)>,
    /// Files whose viewed mark GitHub took back because they changed since.
    updated: BTreeSet<RepoPath>,
    /// What was seen of each file marked viewed.
    seen: viewed::Seen,
    /// What the marks made here on this version replaced.
    replaced: viewed::Replaced,
    comparisons: viewed::Comparisons,
    /// The selected file opens once it is compared with what was seen of it.
    opening_waits: bool,
    mark_wait: viewed::MarkWait,
    /// Updated files whose whole changes were asked for all the same.
    show_whole: BTreeSet<RepoPath>,
    load: LoadState,
    /// True while a refresh runs behind an already listed set of files.
    refreshing: bool,
    context: Option<ReviewContext>,
    loaded_snapshot: Option<Arc<Loaded>>,
    /// The next read brings the discussion too, whether or not GitHub says it
    /// changed.
    force_conversation: bool,
    /// Whether the next load is to read the activity however lately it was.
    activity_asked_for: bool,
    authority_revision: u64,
    range: Option<PullRequestRange>,
    files: Vec<ReviewFile>,
    files_truncated: bool,
    pages: file_pages::Pages,
    file_scroll_id: widget::Id,
    /// The answers of the question the pane asks, this pane's own.
    question_ids: QuestionIds,
    reveal_row: Option<(usize, usize)>,
    rows: Vec<Row>,
    rows_revision: u64,
    file_tree_cache: std::cell::RefCell<FileTreeCache>,
    file_list_mode: FileListMode,
    hide_viewed: bool,
    collapsed_directories: BTreeSet<RepoPath>,
    selected: Option<RepoPath>,
    notice: Option<String>,
    /// What was pressed and why it failed, for as long as `notice` says so: a
    /// read in the background doesn't answer it. Any other notice ends it.
    kept_notice: Option<(Pressed, String)>,
    /// Why the last read of a loaded review failed. It stays, beside the
    /// review read earlier, until a read succeeds.
    read_error: Option<String>,
    /// The load whose adoption keeps `notice`: the reload a review write
    /// starts must not erase the write's own outcome.
    notice_survives_load: Option<u64>,
    /// Why the latest viewed mark failed, for the summary of the operation
    /// it belonged to.
    effects: Vec<Effect>,
    /// What the discussion's code is highlighted in.
    syntax_theme: crate::settings::SyntaxTheme,
}

impl std::fmt::Debug for State {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("State")
            .field("target", &self.target)
            .field("generation", &self.generation)
            .field("load", &self.load)
            .field("files", &self.files.len())
            .field("selected", &self.selected)
            .finish_non_exhaustive()
    }
}

impl Drop for State {
    fn drop(&mut self) {
        // Viewed marks on their way go on without the review.
        self.cancellation.cancel();
        self.list_request.cancel();
        self.search_request.cancel();
    }
}

impl State {
    pub fn with_cache(mut self, cache: Option<Arc<dyn cache::Store>>) -> Self {
        self.cache = cache;
        self
    }

    /// Highlights the code in comments and in the comment being written in
    /// `theme` from now on.
    pub fn set_syntax_theme(&mut self, theme: crate::settings::SyntaxTheme) {
        self.syntax_theme = theme;
        self.discussion.restyle(theme);
        if let Some(description) = &mut self.description {
            description.restyle(theme);
        }
        self.activity.restyle(theme);
        self.issues.restyle(theme);
    }

    fn adopt_cache(&mut self, snapshot: cache::Snapshot) {
        let Some(target) = self.target.clone() else {
            return;
        };
        if snapshot.validate().is_err()
            || !snapshot.key.repository.same_repository(&target.repository)
            || snapshot.key.number != target.pull_request.number
        {
            return;
        }
        let restores = self.discussion.can_restore_drafts();
        self.restore_drafts(snapshot.drafts.clone(), snapshot.drafts_version.clone());
        if restores {
            self.claim_drafts(&snapshot.viewer);
            self.date_lost_write(&snapshot.viewer, snapshot.saved_ms);
        }
        let cached_selection = snapshot.selected;
        self.restore_selection = cached_selection.clone();
        self.seen = viewed::Seen::restored(&snapshot.viewer, &snapshot.viewed_at);
        // The row the review was opened from may have come without it.
        if let Some(target) = &mut self.target
            && target.pull_request.body.is_none()
            && let Some(body) = &snapshot.pull_request.body
        {
            Arc::make_mut(&mut target.pull_request).body = Some(body.clone());
        }
        // A browser row may already know a newer head. Keep only the path
        // preference in that case; cached marks belong to the old head.
        if target.pull_request.head_ref_oid != snapshot.range.head.as_str() {
            return;
        }
        self.cached_viewer = Some(snapshot.viewer.clone());
        self.updated = snapshot.updated;
        self.plan_comparisons(&snapshot.range);
        self.range = Some(snapshot.range);
        self.files = snapshot
            .files
            .into_iter()
            .map(|file| ReviewFile {
                entry: file.entry.clone(),
                viewed: file.viewed,
                sync: if snapshot.unknown_paths.contains(&file.entry.path) {
                    ViewedSync::Unknown
                } else if file.unverified {
                    ViewedSync::Unverified
                } else {
                    ViewedSync::Settled
                },
            })
            .collect();
        self.rebuild_rows();
        self.load = LoadState::Ready;
        let dirty_before_land = self.cache_dirty;
        self.land();
        // Restoring the selection already saved in the cache does not dirty it.
        if !dirty_before_land && self.selected == cached_selection {
            self.cache_dirty = false;
        }
    }

    /// What the cache is to hold of this review, once it is known whose it
    /// is. Its drafts are what is written here, not yet marked as changed.
    fn snapshot(&self) -> Option<cache::Snapshot> {
        let mut review = self.snapshot_without_drafts()?;
        review.drafts = self.local_drafts();
        review.drafts_basis = self.draft_cache_basis();
        Some(review)
    }

    /// Whether enough of the review is loaded to write a cache snapshot.
    fn has_cache_snapshot(&self) -> bool {
        self.target.is_some()
            && self.range.is_some()
            && (self.context.is_some() || self.cached_viewer.is_some())
    }

    fn snapshot_without_drafts(&self) -> Option<cache::Snapshot> {
        let (Some(target), Some(range)) = (&self.target, &self.range) else {
            return None;
        };
        let key =
            PullRequestKey::new(target.repository.clone(), target.pull_request.number).ok()?;
        let mut pull_request = (*target.pull_request).clone();
        pull_request.head_ref_oid = range.head.as_str().to_owned();
        pull_request.base_ref_oid = Some(range.base_tip.as_str().to_owned());
        let viewer = if let Some(context) = &self.context {
            pull_request.id = Some(context.pull_request_id.clone());
            context.viewer.clone()
        } else {
            self.cached_viewer.clone()?
        };
        Some(cache::Snapshot {
            key,
            viewed_at: self.seen.of_viewer(&viewer),
            updated: self
                .files
                .iter()
                .filter(|file| self.updated_since_viewed(file))
                .map(|file| file.entry.path.clone())
                .collect(),
            viewer,
            pull_request,
            range: range.clone(),
            files: self
                .files
                .iter()
                .map(|file| cache::File {
                    entry: file.entry.clone(),
                    viewed: file.viewed,
                    unverified: file.sync != ViewedSync::Settled,
                })
                .collect(),
            unknown_paths: self
                .files
                .iter()
                .filter(|file| matches!(file.sync, ViewedSync::Unknown | ViewedSync::Unlisted))
                .map(|file| file.entry.path.clone())
                .collect(),
            selected: self.selected.clone(),
            drafts: None,
            drafts_changed: false,
            drafts_owner: Some(self.cache_owner.clone()),
            drafts_version: None,
            drafts_basis: None,
            saved_ms: crate::live_read::now_ms(),
        })
    }

    /// Orders a cache write after those before it, whose answers no longer
    /// say what is saved.
    fn next_cache_order(&mut self) -> u64 {
        static ORDER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        self.cache_order = ORDER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.cache_order
    }

    /// Saves what changed, after the save being written if there is one. The
    /// newest change replaces what waits for that.
    fn persist_cache(&mut self) -> ActionTask {
        // A draft saved as being sent stays so until GitHub answers, and a
        // save that overtook that one would have it refused.
        if self.discussion.has_receipt() || !(self.cache_dirty || self.drafts_dirty) {
            return ActionTask::none();
        }
        let Some(store) = self.cache.clone() else {
            self.cache_dirty = false;
            self.drafts_dirty = false;
            self.saved_review = None;
            return ActionTask::none();
        };
        let review = self
            .saved_review
            .as_ref()
            .filter(|_| !self.cache_dirty)
            .cloned()
            .or_else(|| self.snapshot_without_drafts().map(Arc::new));
        let Some(review) = review else {
            // Keep dirty flags until `Cached` or `Loaded` supplies the range
            // and viewer needed to build a cache snapshot.
            if !self.waits_for_draft() {
                self.drop_unsaved_notice();
            }
            return ActionTask::none();
        };
        self.cache_dirty = false;
        self.drafts_dirty = false;
        self.saved_review = None;
        let write_order = cache::WriteOrder::capture();
        self.forget_discarded_draft();
        if let Some(version) = self.saves.withdraw().and_then(|save| save.drafts_version) {
            self.draft_save_withdrawn(&version);
        }
        let drafts = self.local_drafts();
        let drafts_basis = self.draft_cache_basis();
        let drafts_version =
            (self.discussion.drafts_go_out()).then(|| uuid::Uuid::new_v4().to_string());
        if let Some(version) = &drafts_version {
            self.drafts_saving(version.clone(), drafts_basis.clone());
        }
        self.saved_review = drafts.is_some().then(|| Arc::clone(&review));
        let order = self.next_cache_order();
        self.saves.push(cache_saves::Save {
            store,
            review,
            drafts,
            drafts_version,
            drafts_basis,
            saved_ms: crate::live_read::now_ms(),
            generation: self.generation,
            order,
            write_order,
        })
    }

    pub fn new(
        api: Arc<dyn GitHubReviewApi>,
        git: impl crate::repository::PullRequestGit + 'static,
    ) -> Self {
        Self::with_git(api, Arc::new(git))
    }

    /// Names the lists after `pane`, which no other has and which is the same
    /// in every process, so that they [keep their
    /// place](crate::interaction::window_places()).
    pub fn name_lists_after_pane(&mut self, pane: String) {
        self.browser_scroll_id = widget::Id::new(format!("{pane}.pull-requests"));
        self.lists_of = Some(pane);
    }

    /// [`Self::new`] with Git chosen at run time, such as a device's.
    pub fn with_git(api: Arc<dyn GitHubReviewApi>, git: ReviewGit) -> Self {
        Self {
            unavailable_reason: None,
            unavailable_link: None,
            discussion: discussion_ui::DiscussionState::default(),
            existing_checkout: checkout_ui::Confirmation::default(),
            merges: false,
            agents: false,
            steward: None,
            more_menu: None,
            steward_asked: None,
            parked_discussions: Vec::new(),
            api,
            cache: None,
            cache_dirty: false,
            drafts_dirty: false,
            saves: cache_saves::Saves::default(),
            saved_review: None,
            cache_order: 0,
            cache_owner: uuid::Uuid::new_v4().to_string(),
            cache_save_error: None,
            cache_loading: false,
            cached_viewer: None,
            restore_selection: None,
            landing: None,
            description: None,
            activity: activity::Activity::default(),
            issues: issues::Issues::default(),
            git,
            source: None,
            list: ListState::Idle,
            browser_generation: 0,
            list_cursor: None,
            list_request: BrowserRequest::default(),
            search: None,
            search_request: BrowserRequest::default(),
            opening: None,
            open_error: None,
            browser_query: String::new(),
            browser_keys: BTreeMap::new(),
            browser_viewport: crate::interaction::ListScroll::default(),
            browser_scroll_id: widget::Id::unique(),
            lists_of: None,
            last_opened: None,
            browser_filter: BrowserFilter::default(),
            browser_held_at: 0,
            browser_lapse: None,
            pull_requests: Arc::default(),
            observed_reads: Vec::new(),
            requests: request_ui::State::default(),
            target: None,
            generation: 0,
            load_generation: 0,
            last_refresh: None,
            load_started: None,
            shown_as_of_ms: None,
            load_asked_ms: 0,
            review_read_ms: None,
            review_catch_up_owed: false,
            review_catch_up_due: None,
            host_ready_cache: None,
            cancellation: CancellationToken::new(),
            viewed: viewed::Sending::default(),
            left_viewed: Vec::new(),
            viewed_after_load: BTreeMap::new(),
            updated: BTreeSet::new(),
            seen: viewed::Seen::default(),
            replaced: viewed::Replaced::default(),
            comparisons: viewed::Comparisons::default(),
            opening_waits: false,
            mark_wait: viewed::MarkWait::default(),
            show_whole: BTreeSet::new(),
            load: LoadState::Idle,
            refreshing: false,
            context: None,
            loaded_snapshot: None,
            force_conversation: true,
            activity_asked_for: false,
            authority_revision: 0,
            range: None,
            files: Vec::new(),
            files_truncated: false,
            pages: file_pages::Pages::default(),
            file_scroll_id: widget::Id::unique(),
            question_ids: QuestionIds::default(),
            reveal_row: None,
            rows: Vec::new(),
            rows_revision: 0,
            file_tree_cache: std::cell::RefCell::default(),
            file_list_mode: FileListMode::Tree,
            hide_viewed: false,
            collapsed_directories: BTreeSet::new(),
            selected: None,
            notice: None,
            read_error: None,
            notice_survives_load: None,
            kept_notice: None,
            effects: Vec::new(),
            syntax_theme: crate::settings::SyntaxTheme::default(),
        }
    }

    /// Points the state's own list at a repository. A change of source drops
    /// the list and any review of the old one. GitHub's spelling of the
    /// repository a remote named in another case is no change.
    pub fn set_source(&mut self, source: Option<ReviewSource>) -> ActionTask {
        if self.source == source {
            return ActionTask::none();
        }
        if let (Some(held), Some(named)) = (&mut self.source, &source)
            && held.worktree == named.worktree
            && held.repository.same_repository(&named.repository)
        {
            held.repository = named.repository.clone();
            return ActionTask::none();
        }
        if self.block_discussion_navigation() {
            return ActionTask::none();
        }
        self.source = source;
        self.requests.reset();
        std::mem::take(&mut self.list_request).cancel();
        std::mem::take(&mut self.search_request).cancel();
        self.browser_generation = self.browser_generation.wrapping_add(1);
        self.list = ListState::Idle;
        self.list_cursor = None;
        self.search = None;
        self.browser_query.clear();
        self.browser_keys.clear();
        self.browser_viewport.reset();
        self.browser_filter = BrowserFilter::default();
        self.browser_lapse = None;
        self.open_error = None;
        self.host_ready_cache = None;
        self.issues.clear();
        let closed = self.close();
        self.last_opened = None;
        match self.source {
            Some(_) if self.issues.shown => ActionTask::batch([closed, self.load_issues(false)]),
            Some(_) => ActionTask::batch([closed, self.load_list()]),
            None => closed,
        }
    }

    pub fn source(&self) -> Option<&ReviewSource> {
        self.source.as_ref()
    }

    /// Marks the pane's open review and browser lists owed past monotonic
    /// sleep or disconnect recovery without starting a read while hidden or
    /// bypassing GitHub rate-limit pacing.
    pub fn mark_catch_up(&mut self) {
        let now = Instant::now();
        if self.source.is_some() {
            self.list_request.arm_catch_up(now);
            if !self.browser_query.trim().is_empty() {
                self.search_request.arm_catch_up(now);
            }
            self.issues.arm_catch_up(now);
        }
        if self.target.is_some() {
            self.arm_review_catch_up(now);
        }
    }

    fn arm_review_catch_up(&mut self, now: Instant) {
        self.review_catch_up_owed = true;
        self.review_catch_up_due.get_or_insert(now);
    }

    /// Translates `api.polling_ready_at(host)` from the wall clock only when
    /// it changes (or passes while the wall clock still has the host paused),
    /// keeping the one-shot subscription identity stable across unrelated
    /// updates.
    fn cached_host_ready(&mut self, host: &str, wall_now: u64, now: Instant) -> Option<Instant> {
        let ready_at = self
            .api
            .polling_ready_at(host)
            .filter(|&ready_at| ready_at > wall_now);
        let Some(ready_at) = ready_at else {
            self.host_ready_cache = None;
            return None;
        };
        let reuse =
            self.host_ready_cache
                .as_ref()
                .is_some_and(|(cached_host, cached_at, deadline)| {
                    cached_host == host && *cached_at == ready_at && *deadline > now
                });
        if !reuse {
            let deadline = now + crate::github::polling::wait_for(ready_at, wall_now);
            self.host_ready_cache = Some((host.to_owned(), ready_at, deadline));
        }
        self.host_ready_cache.as_ref().map(|(_, _, at)| *at)
    }

    /// The exact next monotonic instant this pane needs a wake — either to
    /// abandon a stuck in-flight read (after `REVIEW_LOAD_LIMIT` for a review,
    /// [`crate::live_read::ABANDON_AFTER`] for the browser's lists), or to run
    /// its next cadence/catch-up read once the host's GitHub budget allows it.
    /// Returns `None` when nothing is scheduled (e.g. unbound pane or active
    /// discussion mutation).
    pub fn next_refresh_at(&mut self, now: Instant, wall_now: u64) -> Option<Instant> {
        if let Some(target) = &self.target {
            if self.refreshing || self.load == LoadState::Loading {
                return self.load_started.map(|at| at + REVIEW_LOAD_LIMIT);
            }
            let rereading_hidden =
                self.pages.error.is_none() && self.hidden_revalidation_origin().is_some();
            if self.discussion_is_busy()
                || !matches!(self.load, LoadState::Ready | LoadState::Failed(_))
            {
                return None;
            }
            let host = target.repository.authority();
            let host_ready = self.cached_host_ready(&host, wall_now, now);
            if rereading_hidden {
                return if self.pages.loading {
                    None
                } else {
                    host_ready
                        .or(self.last_refresh)
                        .or(self.review_catch_up_due)
                };
            }
            let base = if self.review_catch_up_owed {
                self.review_catch_up_due
            } else {
                self.last_refresh.map(|last| last + REVIEW_REFRESH_INTERVAL)
            }?;
            return Some(host_ready.map_or(base, |ready| base.max(ready)));
        }
        let source = self.source.as_ref()?;
        let host = source.repository.authority();
        let host_ready = self.cached_host_ready(&host, wall_now, now);
        if self.shows_issues() {
            return self.issues.next_due(host_ready);
        }
        let open = self.list_request.next_due(host_ready);
        let search = if self.search_request.loading || self.search_refresh_eligible() {
            self.search_request.next_due(host_ready)
        } else {
            None
        };
        match (open, search) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    /// Whether the active browser search query has already started or settled
    /// (so cadence/catch-up refreshes apply to it instead of preempting the
    /// 350ms `BrowserQuery` typing debounce).
    fn search_refresh_eligible(&self) -> bool {
        !self.browser_query.trim().is_empty()
            && (self.current_search().is_some()
                || self.search_request.error.is_some()
                || self.search_request.catch_up_owed)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn browser_is_refreshing(&self) -> bool {
        self.list_request.loading
    }

    /// Whether what is shown of the open pull request is being read again.
    #[cfg(any(test, feature = "test-support"))]
    pub fn review_is_refreshing(&self) -> bool {
        self.refreshing
    }

    pub fn list(&self) -> &ListState {
        &self.list
    }

    pub fn selection_generation(&self) -> u64 {
        self.generation
    }

    pub fn report_checkout_error(&mut self, error: String) {
        self.keep_notice(
            Pressed::Checkout,
            format!("Could not prepare PR checkout. {error}"),
        );
    }

    /// Says why what was pressed failed, until the person dismisses it, reads
    /// the review again or presses it again.
    fn keep_notice(&mut self, pressed: Pressed, said: String) {
        self.notice = Some(said.clone());
        self.kept_notice = Some((pressed, said));
    }

    /// What failed when pressed, while the notice says why.
    fn failed_press(&self) -> Option<&Pressed> {
        (self.kept_notice.as_ref())
            .filter(|(_, said)| self.notice.as_ref() == Some(said))
            .map(|(pressed, _)| pressed)
    }

    /// Clears a notice that a newer read of the review answers.
    fn clear_answered_notice(&mut self) {
        if self.failed_press().is_none() {
            self.notice = None;
        }
    }

    /// Clears why a file couldn't be marked, once GitHub has it as asked.
    fn clear_answered_mark(&mut self) {
        if let Some(Pressed::Mark(path, viewed)) = self.failed_press()
            && self.files.iter().any(|file| {
                file.entry.path == *path
                    && file.viewed == *viewed
                    && file.sync == ViewedSync::Settled
            })
        {
            self.notice = None;
        }
    }

    /// Clears why marking `path` failed, now that it is marked again.
    fn clear_mark_notice(&mut self, path: &RepoPath) {
        let again = match self.failed_press() {
            None | Some(Pressed::Checkout | Pressed::Steward) => false,
            Some(Pressed::Mark(marked, _)) => marked == path,
            Some(Pressed::Marks) => true,
        };
        if again {
            self.notice = None;
        }
    }

    pub fn target(&self) -> Option<&ReviewTarget> {
        self.target.as_ref()
    }

    pub fn load_state(&self) -> &LoadState {
        &self.load
    }

    pub fn files(&self) -> &[ReviewFile] {
        &self.files
    }

    pub fn range(&self) -> Option<&PullRequestRange> {
        self.range.as_ref()
    }

    pub fn selected(&self) -> Option<&RepoPath> {
        self.selected.as_ref()
    }

    /// The pull request the pane is on, from the moment it is asked for: one
    /// opened by its number is still being looked up while there is no
    /// target.
    fn subject(&self) -> Option<(&GitHubRepoKey, u64)> {
        match (&self.target, self.opening) {
            (Some(target), _) => Some((&target.repository, target.pull_request.number)),
            (None, Some(number)) => Some((&self.source.as_ref()?.repository, number)),
            (None, None) => None,
        }
    }

    /// The pull request asked for by number that the source hasn't given:
    /// still looked up, or not found there.
    pub fn unfound(&self) -> Option<u64> {
        self.opening
            .or_else(|| self.open_error.as_ref().map(|(number, _)| *number))
            .filter(|_| self.target.is_none())
    }

    /// Where the pane is, as its tab says it: the title of the pull request or
    /// issue being read, or the list that is shown.
    pub fn tab_title(&self) -> &str {
        match (&self.target, self.opening) {
            (Some(target), _) => &target.pull_request.title,
            (None, Some(number)) => self
                .listed_pull_request(number)
                .map_or("Pull request", |listed| &listed.title),
            (None, None) if self.issues.shown => self.issues_tab_title(),
            (None, None) => "Pull requests",
        }
    }

    /// Whether the pane is on a pull request rather than its list.
    pub fn is_open(&self) -> bool {
        self.subject().is_some()
    }

    /// Whether the pane is on pull request `number` of `repository`.
    pub fn shows(&self, repository: &GitHubRepoKey, number: u64) -> bool {
        self.subject()
            .is_some_and(|(shown, open)| open == number && shown.same_repository(repository))
    }

    /// Resolves a listed number to a target when this state owns the list.
    pub fn listed_target(&self, number: u64) -> Option<ReviewTarget> {
        let source = self.source.as_ref()?;
        let pull_request = self.listed_pull_request(number)?;
        Some(ReviewTarget {
            repository: source.repository.clone(),
            worktree: source.worktree.clone(),
            pull_request: Arc::clone(pull_request),
        })
    }

    /// A pull request the browser holds, from the open list or the current
    /// repository search.
    fn listed_pull_request(&self, number: u64) -> Option<&Arc<PullRequest>> {
        let open = match &self.list {
            ListState::Ready(rows) => rows.as_slice(),
            _ => &[],
        };
        let searched = self.current_search().map_or(&[][..], |search| &search.rows);
        // Prefer the newest GitHub lifecycle, with the open list winning
        // ties. Each row carries only the evidence from its own response.
        searched
            .iter()
            .chain(open)
            .filter(|row| row.pull_request().number == number)
            .max_by_key(|row| row.evidence_order())
            .map(ListedPullRequest::pull_request_arc)
    }

    /// Search results for the query now in the browser, if they have loaded.
    fn current_search(&self) -> Option<&RepositorySearch> {
        let query = self.browser_query.trim();
        self.search
            .as_ref()
            .filter(|search| !query.is_empty() && search.query == query)
    }
}

/// Shell-level follow-ups remaining after [`State::apply_repository_effects`]
/// has routed every repository-runtime effect into a [`crate::repository_widget::RepositoryRuntime`].
pub struct AppliedRepositoryEffects {
    /// Tasks emitted by [`crate::repository_widget::RepositoryRuntime::update`].
    pub repository_tasks: Vec<iced::Task<crate::repository_widget::RepositoryAction>>,
    /// External URLs to open in the shell's browser or system opener.
    pub open_urls: Vec<Url>,
    /// The page on GitHub to open there of what is open here, if any (last
    /// wins).
    pub open_page: Option<Url>,
    /// Pull-request checkout requested by the review, if any (last wins).
    pub checkout: Option<CheckoutTarget>,
    /// Existing checkout directory the user asked to open, if any (last wins).
    pub open_checkout: Option<PathBuf>,
    /// Updated selected PR number for shells that persist selection (last wins).
    pub selection_changed: Option<Option<u64>>,
    /// Whether descriptions are to be shown with their sections open, for
    /// shells that show and remember it (last wins).
    pub descriptions_open: Option<bool>,
    /// The pull request the person asked to merge, if any (last wins).
    pub merge: Option<crate::github::merging::Asked>,
    /// What the person asked of the steward queue, if anything (last wins).
    pub steward: Option<crate::steward_ui::Command>,
    /// What the person wants to ask an agent, if anything (last wins).
    pub ask_agent: Option<AgentAsk>,
    /// What they want to ask one about an issue, if anything (last wins).
    pub ask_about_issue: Option<IssueAsk>,
    /// The quote the person wants to ask an agent about, if any (last wins).
    pub ask_about: Option<String>,
    /// What the person did as they go through a list, if anything (last wins).
    pub triage: Option<Triage>,
    /// What was refused that the review may not show, if anything (last wins).
    pub refused: Option<String>,
    /// Gives the keyboard to a comment that waited for its changes, or to
    /// what an answer from GitHub left it, for the shell to run unless the
    /// person is in another pane by now.
    pub focus: ActionTask,
}

impl State {
    /// Drains all accumulated [`Effect`]s, applies the repository-runtime
    /// effects (`OpenFile`, `NextChange`, `PreviousChange`, `CloseFile`,
    /// `RevealFileDiscussion`, `RevealLineDiscussion`, `RevealLine`,
    /// `ReturnKeyboard`, `CatchKeyboard`) directly to `runtime`, and returns
    /// the remaining shell-level actions (URLs, checkout, selection
    /// persistence).
    ///
    /// Shared by both `cagents-ui` and `ceditor` so review-to-diff routing stays
    /// identical across shells.
    pub fn apply_repository_effects(
        &mut self,
        card: crate::model::CardId,
        runtime: &mut crate::repository_widget::RepositoryRuntime,
    ) -> AppliedRepositoryEffects {
        use crate::repository_widget::RepositoryAction;

        let mut applied = AppliedRepositoryEffects {
            repository_tasks: Vec::new(),
            open_urls: Vec::new(),
            open_page: None,
            checkout: None,
            open_checkout: None,
            selection_changed: None,
            descriptions_open: None,
            merge: None,
            steward: None,
            ask_agent: None,
            ask_about_issue: None,
            ask_about: None,
            triage: None,
            refused: None,
            focus: ActionTask::none(),
        };
        // Before the file an effect opens is shown, or not, for them.
        runtime.set_discussed_files(self.discussed_files());
        for effect in self.effects_on(runtime) {
            match effect {
                Effect::OpenFile {
                    path,
                    old_path,
                    basis,
                } => applied.repository_tasks.push(runtime.update(
                    RepositoryAction::OpenCommittedFile {
                        card,
                        path,
                        old_path,
                        basis,
                    },
                )),
                Effect::NextChange => applied
                    .repository_tasks
                    .push(runtime.update(RepositoryAction::NextChange { card })),
                Effect::PreviousChange => applied
                    .repository_tasks
                    .push(runtime.update(RepositoryAction::PreviousChange { card })),
                Effect::CloseFile => applied
                    .repository_tasks
                    .push(runtime.update(RepositoryAction::BackToFiles { card })),
                Effect::RevealFileDiscussion => applied
                    .repository_tasks
                    .push(runtime.update(RepositoryAction::RevealDiffTop { card })),
                Effect::RevealLineDiscussion { side, line } => applied
                    .repository_tasks
                    .push(runtime.update(RepositoryAction::RevealDiffLine { card, side, line })),
                Effect::RevealLine { side, line } => applied
                    .repository_tasks
                    .push(runtime.reveal_reviewed_line(side, line)),
                // Someone at the pointer isn't on the keyboard.
                Effect::ReturnKeyboard(_) if crate::interaction::pointer_pressed_last() => {}
                // On another control it would keep the comment gone to from
                // taking it.
                Effect::ReturnKeyboard(_) if self.awaits_composer(runtime) => {}
                Effect::ReturnKeyboard(opener) => {
                    let fallback = runtime
                        .diff_focus_target(card)
                        .unwrap_or_else(|| self.question_ids.review.clone());
                    let opener = opener.unwrap_or_else(|| fallback.clone());
                    applied.repository_tasks.push(
                        crate::ui_controls::keep_keyboard(opener, fallback)
                            .chain(crate::interaction::reveal_focused()),
                    );
                }
                Effect::CatchKeyboard(control) => {
                    if let Some(control) = control
                        .or_else(|| runtime.diff_focus_target(card))
                        .filter(|control| self.catches_keyboard(control))
                    {
                        applied.focus = crate::workspace_widget::focus_if_unheld(control);
                    }
                }
                Effect::OpenUrl(url) => applied.open_urls.push(url),
                Effect::OpenPage(url) => applied.open_page = Some(url),
                Effect::Checkout(target) => applied.checkout = Some(target),
                Effect::OpenCheckout(path) => applied.open_checkout = Some(path),
                Effect::SelectionChanged(number) => applied.selection_changed = Some(number),
                Effect::DescriptionsOpen(open) => applied.descriptions_open = Some(open),
                Effect::Merge(asked) => applied.merge = Some(asked),
                Effect::Steward(command) => applied.steward = Some(command),
                Effect::AskAgent(ask) => applied.ask_agent = Some(ask),
                Effect::AskAboutIssue(ask) => applied.ask_about_issue = Some(ask),
                Effect::AskAbout(quote) => applied.ask_about = Some(quote),
                Effect::Triage(triage) => applied.triage = Some(triage),
                Effect::Refused(said) => applied.refused = Some(said),
            }
        }
        let composer_anchor = self
            .line_composer_anchor()
            .filter(|_| self.is_current(runtime.selected_diff_basis()));
        runtime.sync_review_line_anchor(card, composer_anchor);
        applied
    }

    /// Takes the effects to carry out on `runtime`. What scrolls the selected
    /// file opens it first where `runtime` has gone from it, as by Back or to a
    /// file of the worktree.
    /// Nothing opens over edits that aren't saved, nor scrolls there.
    fn effects_on(&mut self, runtime: &crate::repository_widget::RepositoryRuntime) -> Vec<Effect> {
        let mut effects = self.take_effects();
        if runtime.blocks_navigation() {
            effects.retain(|effect| !effect.opens() && !effect.scrolls());
            self.discussion.focus_waits = false;
            return effects;
        }
        if effects.iter().any(Effect::scrolls)
            && !effects.iter().any(Effect::opens)
            && self.is_left_in(runtime)
            && let Some(index) = (self.selected.as_ref()).and_then(|path| self.file_index(path))
        {
            self.emit_open(index);
            effects.splice(..0, self.take_effects());
        }
        effects
    }

    /// Resolves `Action::Select(number)` against the review's listed PRs (with
    /// an optional host-provided fallback target) into `Action::Open(target)`,
    /// returning `None` when the selected PR is unknown. All other actions pass
    /// through unchanged.
    pub fn resolve_action(
        &self,
        action: Action,
        fallback: impl FnOnce(u64) -> Option<ReviewTarget>,
    ) -> Option<Action> {
        match action {
            Action::Select(number) => self
                .listed_target(number)
                .or_else(|| fallback(number))
                .map(Action::Open),
            action => Some(action),
        }
    }

    /// Updates review state for `action` and immediately drains accumulated
    /// repository/shell effects against `runtime` so no host can leave pending
    /// review effects undrained in the outbox.
    pub fn apply_action(
        &mut self,
        card: crate::model::CardId,
        mut action: Action,
        runtime: &mut crate::repository_widget::RepositoryRuntime,
    ) -> (ActionTask, AppliedRepositoryEffects) {
        // What answers a read is no press, and is refused without a word.
        let pressed = !action.allowed_while_modal();
        let left = self.is_left_in(runtime);
        let shows_file = runtime.selected_path().is_some();
        if let Action::Discussion(discussion_ui::Action::Reanchored { away, .. }) = &mut action {
            *away = left && !(shows_file && runtime.reviews_pull_request());
        }
        // Back goes to another file or version than the one this would mark.
        let task =
            if matches!(action, Action::MarkViewedAndAdvance) && self.context.is_some() && left {
                let why = if shows_file {
                    NOT_UNDER_REVIEW
                } else {
                    NO_FILE_OPEN
                };
                self.notice = Some(why.into());
                ActionTask::none()
            } else if runtime.shows_earlier_rows() && self.marks_shown(&action, runtime) {
                self.notice = Some(viewed::STILL_READ.into());
                ActionTask::none()
            } else {
                let action = self.step_past_changes(action, runtime);
                self.update(action)
            };
        if pressed
            && let Some(why) = kept_open(runtime)
            && self.effects.iter().any(|it| it.opens() || it.scrolls())
        {
            self.notice = Some(why.into());
        }
        let mut applied = self.apply_repository_effects(card, runtime);
        applied.focus = ActionTask::batch([applied.focus, self.changes_read(card, runtime)]);
        let task = match self.stays_in_view(runtime) {
            Some(stays) => ActionTask::batch([task, stays]),
            None => task,
        };
        (task, applied)
    }

    /// Turns a step past the changes of the file `runtime` shows into opening
    /// the file beside it, at the change nearest to the one left. Any other
    /// action stays as it is.
    fn step_past_changes(
        &mut self,
        action: Action,
        runtime: &mut crate::repository_widget::RepositoryRuntime,
    ) -> Action {
        use crate::repository_widget::DiffStart;

        let (forward, start) = match action {
            Action::NextChange => (true, DiffStart::FirstChange),
            Action::PreviousChange => (false, DiffStart::LastChange),
            action => return action,
        };
        let Some(next) = self.file_past_changes(runtime, forward) else {
            return action;
        };
        self.close_unwritten_comment();
        let path = self.files[next].entry.path.clone();
        runtime.open_at(path.as_path().to_owned(), start);
        Action::SelectFile(path)
    }

    /// Whether the next change, or with `forward` false the one before, is in
    /// another file than the one `runtime` shows.
    pub fn goes_past_changes(
        &self,
        runtime: &crate::repository_widget::RepositoryRuntime,
        forward: bool,
    ) -> bool {
        self.file_past_changes(runtime, forward).is_some()
    }

    /// The file the next change is in, or with `forward` false the one
    /// before, once the file `runtime` shows has none left that way. `None` at
    /// the list's ends, and while the selected file is still to be opened.
    fn file_past_changes(
        &self,
        runtime: &crate::repository_widget::RepositoryRuntime,
        forward: bool,
    ) -> Option<usize> {
        // A shell can show a file of its own beside an open review.
        if self.selected.is_none()
            || self.opening_waits
            || !runtime.reviews_pull_request()
            || !runtime.ends_changes(forward)
            || runtime.blocks_navigation()
        {
            return None;
        }
        // Back may have gone to another file than the selected one.
        let path = runtime.selected_path()?;
        let shown = self
            .files
            .iter()
            .position(|file| file.entry.path.as_path() == path)?;
        self.file_beside(Some(shown), forward)
    }

    /// Whether `action` marks the file `runtime` shows as viewed.
    fn marks_shown(
        &self,
        action: &Action,
        runtime: &crate::repository_widget::RepositoryRuntime,
    ) -> bool {
        let Some(index) = self
            .selected
            .as_ref()
            .filter(|selected| runtime.selected_path() == Some(selected.as_path()))
            .and_then(|selected| self.file_index(selected))
            .filter(|index| !self.files[*index].viewed)
        else {
            return false;
        };
        match action {
            Action::Fenced { action, .. } => self.marks_shown(action, runtime),
            Action::MarkViewedAndAdvance => true,
            Action::ToggleViewed(path) => *path == self.files[index].entry.path,
            Action::SetDirectoryViewed {
                directory,
                viewed: true,
            } => self.files_under(directory).contains(&index),
            _ => false,
        }
    }

    /// Whether `runtime` shows another file or version than the selected one,
    /// which hasn't just changed, or none.
    fn is_left_in(&self, runtime: &crate::repository_widget::RepositoryRuntime) -> bool {
        self.selected.as_ref().is_some_and(|selected| {
            self.range.is_some()
                && !self.opening_waits
                && (runtime.selected_path() != Some(selected.as_path())
                    || !self.is_current(runtime.selected_diff_basis()))
        })
    }

    /// Takes the effects accumulated since the last drain, oldest first.
    pub fn take_effects(&mut self) -> Vec<Effect> {
        std::mem::take(&mut self.effects)
    }

    fn fenced(&self, action: Action) -> Action {
        Action::Fenced {
            generation: self.generation,
            authority_revision: self.authority_revision,
            action: Box::new(action),
        }
    }

    pub fn update(&mut self, action: Action) -> ActionTask {
        let described = self.shows_description();
        let task = self.update_inner(action);
        let activity = if !described && self.shows_description() {
            self.refresh_activity(false)
        } else {
            ActionTask::none()
        };
        self.keep_early_text();
        let generation = self.generation;
        let authority_revision = self.authority_revision;
        let reveal = self
            .reveal_row
            .take()
            .map_or_else(ActionTask::none, |(position, depth)| {
                file_pages::reveal_row(self.file_scroll_id.clone(), position, depth).map(
                    move |action| Action::Fenced {
                        generation,
                        authority_revision,
                        action: Box::new(Action::FilePage(action)),
                    },
                )
            });
        let describe = self.describe();
        let page = self.load_file_page(false);
        self.open_if_known();
        let limit = self.limit_mark_wait();
        ActionTask::batch([
            task,
            activity,
            reveal,
            describe,
            page,
            limit,
            self.persist_cache(),
        ])
    }

    fn update_inner(&mut self, action: Action) -> ActionTask {
        match action {
            Action::FilePage(action) => self.page_action(action),
            Action::Cached { generation, result } => {
                if generation != self.generation || !self.cache_loading || self.context.is_some() {
                    return ActionTask::none();
                }
                self.cache_loading = false;
                let mut comparing = ActionTask::none();
                match result {
                    Ok(Some(snapshot)) => {
                        self.adopt_cache(Arc::unwrap_or_clone(snapshot));
                        comparing = self.start_comparisons();
                    }
                    Ok(None) => {}
                    Err(error) => {
                        self.notice = Some(format!("Could not read review cache: {error}"))
                    }
                }
                self.refreshing = self.load == LoadState::Ready;
                ActionTask::batch([comparing, self.start_load()])
            }
            Action::CacheSaved {
                generation,
                order,
                draft_version,
                result,
            } => {
                if generation == self.generation
                    && let Some(version) = &draft_version
                {
                    let answer = match &result {
                        Ok(true) => discussion_ui::DraftSaved::Kept,
                        Ok(false) => discussion_ui::DraftSaved::Overtaken,
                        Err(_) => discussion_ui::DraftSaved::Failed,
                    };
                    self.draft_save_answered(version, answer);
                }
                if generation == self.generation && order == self.cache_order {
                    match result {
                        Ok(_) => {
                            self.cache_save_error = None;
                            self.drafts_cache_saved();
                        }
                        Err(error) => {
                            self.cache_save_error = Some(error);
                            if !self.waits_for_draft() {
                                self.drop_unsaved_notice();
                            }
                        }
                    }
                }
                ActionTask::none()
            }
            Action::RetryCacheSave => {
                self.cache_dirty = true;
                self.cache_save_error = None;
                self.drop_unsaved_notice();
                // The button leaves with what it answered.
                self.effects
                    .push(Effect::ReturnKeyboard(self.open_composer()));
                if !self.has_cache_snapshot() {
                    return self.refresh();
                }
                ActionTask::none()
            }
            Action::BrowserFenced { generation, action } => {
                if generation != self.browser_generation {
                    return ActionTask::none();
                }
                self.update(*action)
            }
            Action::Fenced {
                generation,
                authority_revision,
                action,
            } => {
                if generation != self.generation || authority_revision != self.authority_revision {
                    return ActionTask::none();
                }
                self.update(*action)
            }
            Action::Discussion(action) => self.update_discussion(action),
            Action::Activity(action) => self.update_activity(action),
            Action::Issues(action) => self.update_issues(action),
            Action::SetSource(source) => self.set_source(source),
            Action::BrowserFocused => self.refresh_if_due(Instant::now()),
            Action::LoadList => self.load_list(),
            Action::LoadMore => {
                if self.browser_query.trim().is_empty() {
                    self.load_open_list(true)
                } else {
                    self.load_search(true)
                }
            }
            Action::BrowserQuery(query) => {
                let changed = query.trim() != self.browser_query.trim();
                self.browser_query = query.clone();
                if !changed {
                    return ActionTask::none();
                }
                // A failed open belongs to the number it was asked for.
                self.open_error = None;
                // Another list has no place to go on from yet.
                self.last_opened = None;
                self.browser_viewport.reset();
                // A search for older text is obsolete, and so is its error.
                // The open list it filters locally is unaffected.
                self.search_request.cancel();
                self.search_request.last_refresh = None;
                self.search_request.error = None;
                ActionTask::batch([
                    iced::widget::operation::scroll_to(
                        self.browser_scroll_id.clone(),
                        iced::widget::operation::AbsoluteOffset { x: 0.0, y: 0.0 },
                    ),
                    ActionTask::perform(
                        async move {
                            tokio::time::sleep(Duration::from_millis(350)).await;
                            Action::BrowserSearch(query)
                        },
                        |action| action,
                    ),
                ])
            }
            Action::BrowserSearch(query) => {
                if self.browser_query != query {
                    ActionTask::none()
                } else if !query.trim().is_empty() {
                    self.load_search(false)
                } else if !(matches!(self.list, ListState::Ready(_)) || self.list_request.loading) {
                    self.load_open_list(false)
                } else {
                    // Clearing a search returns to the open list it kept.
                    ActionTask::none()
                }
            }
            Action::BrowserViewport { offset, height } => {
                self.browser_viewport.reported(offset, height);
                ActionTask::none()
            }
            Action::BrowserFilterIndex(index) => {
                if let Some(filter) = BrowserFilter::ALL.get(index) {
                    if self.browser_filter != *filter {
                        self.last_opened = None;
                    }
                    self.browser_filter = *filter;
                    self.browser_viewport.reset();
                }
                iced::widget::operation::scroll_to(
                    self.browser_scroll_id.clone(),
                    iced::widget::operation::AbsoluteOffset { x: 0.0, y: 0.0 },
                )
            }
            Action::BrowserLapsed(at) => {
                if self
                    .browser_lapse
                    .as_ref()
                    .is_some_and(|(due, _)| *due == at)
                {
                    self.hold_browser_pull_requests(browser_unix_ms().max(at))
                } else {
                    ActionTask::none()
                }
            }
            Action::ListLoaded {
                generation,
                reader,
                result,
            } => {
                let succeeded = result.is_ok();
                let loaded = if self.list_request.answers(generation) {
                    self.list_request.loading = false;
                    self.list_request.started_instant = None;
                    self.open_list_loaded(result, reader)
                } else if self.search_request.answers(generation) {
                    self.search_request.loading = false;
                    self.search_request.started_instant = None;
                    self.search_loaded(result, reader);
                    ActionTask::none()
                } else {
                    return ActionTask::none();
                };
                if succeeded {
                    ActionTask::batch([loaded, self.hold_browser_pull_requests(browser_unix_ms())])
                } else {
                    loaded
                }
            }
            Action::Select(number) => match self.listed_target(number) {
                Some(target) => self.open(target),
                None => ActionTask::none(),
            },
            Action::OpenNumber(number) => self.open_number(number),
            Action::RetryBrowser => {
                let list = if !self.list_request.loading
                    && (self.list_request.error.is_some()
                        || matches!(self.list, ListState::Failed(_)))
                {
                    self.load_open_list(false)
                } else {
                    ActionTask::none()
                };
                let search = if !self.search_request.loading && self.search_request.error.is_some()
                {
                    self.load_search(false)
                } else {
                    ActionTask::none()
                };
                ActionTask::batch([list, search])
            }
            Action::TargetLoaded {
                generation,
                number,
                result,
            } => {
                if generation != self.generation {
                    return ActionTask::none();
                }
                match result {
                    Ok(target) => {
                        let landing = self.landing;
                        let task = self.open(target);
                        self.landing = landing;
                        task
                    }
                    Err(message) => {
                        self.opening = None;
                        self.open_error = Some((number, message));
                        self.return_to_list()
                    }
                }
            }
            Action::Open(target) => self.open(target),
            Action::Loaded {
                generation,
                load,
                result,
            } => {
                if generation != self.generation || load != self.load_generation {
                    return ActionTask::none();
                }
                self.refreshing = false;
                let load_started = self.load_started.take();
                // The next one waits its turn from here, so that a slow read
                // isn't followed by another at once.
                self.last_refresh = Some(Instant::now());
                match result {
                    Ok(loaded) => {
                        self.review_read_ms = Some(crate::live_read::now_ms());
                        self.shown_as_of_ms = Some(self.load_asked_ms);
                        let unchanged_conversation = !self.force_conversation
                            && loaded.context.pending.is_none()
                            && self.discussion.has_conversation()
                            && self.loaded_snapshot.as_ref().is_some_and(|previous| {
                                loaded.discussion_stamp.is_some()
                                    && loaded.discussion_stamp == previous.discussion_stamp
                                    && self.discussion.is_read_as(&loaded.context.viewer)
                                    && same_diff_authority(&loaded.context, &previous.context)
                            });
                        // Something was said or done since the last read of it.
                        let touched = self.loaded_snapshot.as_ref().is_some_and(|previous| {
                            previous.discussion_stamp != loaded.discussion_stamp
                        });
                        self.loaded_snapshot = Some(loaded.clone());
                        self.adopt(&loaded);
                        if let Some(reader) = loaded.reader
                            && let Some(target) = &mut self.target
                        {
                            let read_at = self.load_asked_ms;
                            let read = crate::work::Read {
                                at_unix_ms: read_at,
                                reader,
                                checks_at_unix_ms: 0,
                            };
                            self.observed_reads
                                .push((Arc::clone(&target.pull_request), Some(read)));
                            if self.pull_requests.show_target(
                                &mut target.pull_request,
                                Some(reader),
                                read_at,
                            ) {
                                self.cache_dirty = true;
                            }
                        }
                        self.look_for_pictures_again();
                        let looking = self.look_for_lost_write();
                        let mut comparing = ActionTask::batch([self.start_comparisons(), looking]);
                        if touched {
                            comparing =
                                ActionTask::batch([comparing, self.activity_touched(load_started)]);
                        }
                        if let Some(shown) = self.show_discussion_ahead() {
                            return ActionTask::batch([comparing, shown]);
                        }
                        if unchanged_conversation {
                            return comparing;
                        }
                        return ActionTask::batch([comparing, self.load_discussion()]);
                    }
                    Err(message) => {
                        self.pages.hidden_reread = false;
                        self.discussion_unread(&message);
                        if self.target.as_ref().is_some_and(|target| {
                            self.api
                                .polling_rate_limit(&target.repository.authority())
                                .is_some()
                        }) {
                            self.arm_review_catch_up(Instant::now());
                        }
                        if self.load == LoadState::Loading {
                            self.load = LoadState::Failed(message);
                            self.settle_unloaded_draft_notice();
                        } else {
                            self.read_error = Some(message);
                        }
                    }
                }
                ActionTask::none()
            }
            Action::Compared {
                comparisons,
                seen,
                compared,
            } => {
                self.compared(comparisons, seen, compared);
                ActionTask::none()
            }
            Action::MarkOverdue(wait) => {
                self.mark_overdue(wait);
                ActionTask::none()
            }
            Action::Refresh => self.refresh(),
            Action::RefreshIfDue(now) => self.refresh_if_due(now),
            Action::CatchUp => {
                let now = Instant::now();
                let (abandoned_review, abandoned_list, abandoned_search) =
                    self.abandon_stuck_reads(now, crate::live_read::ABANDON_AFTER);
                // Abandoning pre-sleep reads before marking catch-up lets wake
                // or reconnect replace a hung pre-sleep read right away without
                // leaving a spurious timeout banner visible while catching up.
                if abandoned_review && self.read_error.as_deref() == Some(TIMED_OUT) {
                    self.read_error = None;
                }
                if abandoned_list && self.list_request.error.as_deref() == Some(TIMED_OUT) {
                    self.list_request.error = None;
                }
                if abandoned_search && self.search_request.error.as_deref() == Some(TIMED_OUT) {
                    self.search_request.error = None;
                }
                self.mark_catch_up();
                self.refresh_if_due(now)
            }
            Action::Close => {
                let was_open = self.is_open();
                let closed = self.close();
                if was_open && !self.is_open() {
                    ActionTask::batch([closed, self.return_to_list()])
                } else {
                    closed
                }
            }
            Action::ShowDescription(number) => self.show_page_of(number, Page::Conversation),
            Action::ShowPage(number, page) => self.show_page_of(number, page),
            Action::ReviewChanges(number) => {
                self.go_on_to(number, description::Landing::Changes);
                ActionTask::none()
            }
            Action::ResumeReview(number) => {
                self.go_on_to(number, description::Landing::LastFile);
                ActionTask::none()
            }
            Action::Description(action) => {
                self.update_description(action);
                ActionTask::none()
            }
            Action::Merge(asked) => {
                self.effects.push(Effect::Merge(asked));
                ActionTask::none()
            }
            Action::MoreMenu(open) => self.show_more_menu(open),
            Action::DismissMoreMenu(opener) => {
                self.more_menu = None;
                crate::ui_controls::return_focus(opener)
            }
            Action::Steward(command) => {
                self.notice = None;
                self.steward_asked = Some(command.clone());
                // What it opens takes the keyboard.
                let leaves = matches!(
                    command,
                    crate::steward_ui::Command::OpenAgent(..)
                        | crate::steward_ui::Command::OpenPrMerger
                );
                self.effects.push(Effect::Steward(command));
                let back = self.leave_more_menu();
                if leaves { ActionTask::none() } else { back }
            }
            Action::SetDescriptionsOpen(open) => {
                self.set_descriptions_open(open);
                self.effects.push(Effect::DescriptionsOpen(open));
                self.leave_more_menu()
            }
            Action::SelectFile(path) => {
                self.select_file(path);
                ActionTask::none()
            }
            Action::ToggleDirectory(path) => {
                let innermost = self
                    .rows
                    .iter()
                    .find(|row| row.file.is_none() && row.path == path)
                    .map_or(&path, |row| &row.innermost);
                toggle_folded(&mut self.collapsed_directories, &path, innermost);
                self.clamp_file_viewport();
                ActionTask::none()
            }
            Action::NextFile => {
                self.step_file(1);
                ActionTask::none()
            }
            Action::PreviousFile => {
                self.step_file(-1);
                ActionTask::none()
            }
            Action::NextUnviewed => {
                self.next_unviewed();
                ActionTask::none()
            }
            Action::NextChange | Action::PreviousChange => {
                if self.selected.is_some() {
                    self.effects.push(if matches!(action, Action::NextChange) {
                        Effect::NextChange
                    } else {
                        Effect::PreviousChange
                    });
                }
                ActionTask::none()
            }
            Action::SetFileListMode(mode) => {
                self.file_list_mode = mode;
                self.rebuild_rows();
                self.clamp_file_viewport();
                ActionTask::none()
            }
            Action::ToggleHideViewed => {
                self.hide_viewed = !self.hide_viewed;
                self.clamp_file_viewport();
                ActionTask::none()
            }
            Action::ToggleViewed(path) => {
                let Some(index) = self.file_index(&path) else {
                    return ActionTask::none();
                };
                let viewed = !self.files[index].viewed;
                self.set_viewed(vec![index], viewed)
            }
            Action::SetDirectoryViewed { directory, viewed } => {
                let indices = self.files_under(&directory);
                self.set_viewed(indices, viewed)
            }
            Action::ShowWhole { path, whole } => {
                if whole {
                    self.show_whole.insert(path.clone());
                } else {
                    self.show_whole.remove(&path);
                }
                self.select_file(path);
                ActionTask::none()
            }
            Action::MarkViewedAndAdvance => {
                if self.context.is_none() {
                    return ActionTask::none();
                }
                let Some(index) = self
                    .selected
                    .as_ref()
                    .and_then(|path| self.file_index(path))
                else {
                    return ActionTask::none();
                };
                if self.files[index].sync == ViewedSync::Unknown {
                    self.notice = Some("Viewed state is still loading. Wait for the remaining files, then try again.".into());
                    self.pages.error = None;
                    self.pages.hydrate_all = true;
                    return ActionTask::none();
                }
                if self.refuses_unread(&[index]) {
                    return ActionTask::none();
                }
                let task = self.set_viewed(vec![index], true);
                self.next_unviewed();
                if self.files.iter().all(|file| file.viewed) {
                    self.notice = Some("Every file is viewed.".into());
                } else if !self.files.iter().any(ReviewFile::is_to_view) {
                    self.notice = Some("Every file GitHub lists is viewed.".into());
                }
                task
            }
            Action::ViewedApplied {
                sending,
                number,
                results,
            } => {
                self.viewed_applied(sending, number, results);
                ActionTask::none()
            }
            Action::ViewedBatchSummary {
                sending,
                number,
                shortfall,
                total,
            } => {
                if sending != self.viewed.id() {
                    if shortfall.refused > 0 {
                        self.refused_since(number, Pressed::Marks, shortfall.summary(total));
                    }
                } else {
                    // One summary for the whole operation, replacing the
                    // notices of its batches.
                    self.report_shortfall(&shortfall, total);
                }
                ActionTask::none()
            }
            Action::OpenUrl(url) => {
                self.effects.push(Effect::OpenUrl(url));
                ActionTask::none()
            }
            Action::Checkout => {
                if !self.refreshing
                    && !self.existing_checkout.busy()
                    && let (Some(target), Some(context), Some(range)) =
                        (&self.target, &self.context, &self.range)
                    && context.head_oid == range.head.as_str()
                {
                    self.notice = None;
                    self.effects.push(Effect::Checkout(CheckoutTarget {
                        repository: target.worktree.clone(),
                        number: target.pull_request.number,
                        head: range.head.clone(),
                        pull_request: Some(
                            PullRequestKey::new(
                                target.repository.clone(),
                                target.pull_request.number,
                            )
                            .expect("validated PR identity"),
                        ),
                        head_ref_name: target.pull_request.head_ref_name.clone(),
                        head_repository: target.pull_request.head_repository_key(),
                    }));
                }
                self.leave_more_menu()
            }
            Action::ExistingCheckout(action) => self.update_existing_checkout(action),
            Action::DismissNotice => {
                if self.notice.take().is_some() {
                    self.effects
                        .push(Effect::ReturnKeyboard(self.open_composer()));
                }
                ActionTask::none()
            }
        }
    }

    /// Reloads the open list and, while there is a query, its search.
    fn load_list(&mut self) -> ActionTask {
        ActionTask::batch([self.load_open_list(false), self.load_search(false)])
    }

    fn open_number(&mut self, number: u64) -> ActionTask {
        let Some(source) = self.source.clone() else {
            return ActionTask::none();
        };
        if self.opening == Some(number) {
            return ActionTask::none();
        }
        if self.reviews(&source.repository, &source.worktree, number) {
            return self.reopen(None);
        }
        if self.block_discussion_navigation() {
            return ActionTask::none();
        }
        let closed = self.close();
        self.leave_issues();
        self.opening = Some(number);
        self.last_opened = Some(number);
        self.open_error = None;
        let generation = self.generation;
        let cancellation = self.cancellation.clone();
        let api = Arc::clone(&self.api);
        let cache = self.cache.clone();
        let load = ActionTask::perform(
            async move {
                let result = tokio::task::spawn_blocking(move || {
                    let key = PullRequestKey::new(source.repository.clone(), number)
                        .map_err(|error| error.to_string())?;
                    if let Some(cache) = cache
                        && let Ok(Some(snapshot)) = cache.load(&key)
                    {
                        return Ok(ReviewTarget {
                            repository: source.repository,
                            worktree: source.worktree,
                            pull_request: Arc::new(snapshot.pull_request),
                        });
                    }
                    api.pull_request(&key, &cancellation)
                        .map(|pull_request| ReviewTarget {
                            repository: source.repository,
                            worktree: source.worktree,
                            pull_request: Arc::new(pull_request),
                        })
                        .map_err(read_failure)
                })
                .await
                .unwrap_or_else(|error| Err(format!("Pull request lookup failed: {error}")));
                Action::TargetLoaded {
                    generation,
                    number,
                    result,
                }
            },
            |action| action,
        );
        ActionTask::batch([closed, load])
    }

    /// Requests the open list, keeping the depth already loaded unless
    /// `append` asks for the next page.
    fn load_open_list(&mut self, append: bool) -> ActionTask {
        if append && (self.list_request.loading || self.list_cursor.is_none()) {
            return ActionTask::none();
        }
        let Some(source) = self.source.clone() else {
            return ActionTask::none();
        };
        if let Some(message) = browser_paused(self.api.as_ref(), &source) {
            self.list_request.paused = true;
            self.list_request.arm_catch_up(Instant::now());
            if matches!(self.list, ListState::Ready(_)) {
                self.list_request.error = Some(message);
            } else {
                self.list = ListState::Failed(message);
                self.list_request.error = None;
            }
            return ActionTask::none();
        }
        let loaded = match &self.list {
            ListState::Ready(rows) => rows.len(),
            _ => {
                self.list = ListState::Loading;
                0
            }
        };
        let cursor = append.then(|| self.list_cursor.clone()).flatten();
        let generation = self.next_browser_generation();
        let cancellation = self.list_request.start(generation, append, String::new());
        fetch_browser_pages(
            Arc::clone(&self.api),
            source,
            String::new(),
            cursor,
            page_limit(append, loaded),
            cancellation,
            generation,
        )
    }

    /// Searches the repository for the browser's query, keeping the depth
    /// already loaded for it unless `append` asks for the next page.
    fn load_search(&mut self, append: bool) -> ActionTask {
        let query = self.browser_query.trim().to_owned();
        if query.is_empty() {
            return ActionTask::none();
        }
        let (loaded, next) = self.current_search().map_or((0, None), |search| {
            (search.rows.len(), search.cursor.clone())
        });
        if append && (self.search_request.loading || next.is_none()) {
            return ActionTask::none();
        }
        let Some(source) = self.source.clone() else {
            return ActionTask::none();
        };
        if let Some(message) = browser_paused(self.api.as_ref(), &source) {
            self.search_request.error = Some(message);
            self.search_request.paused = true;
            self.search_request.arm_catch_up(Instant::now());
            return ActionTask::none();
        }
        let cursor = if append { next } else { None };
        let generation = self.next_browser_generation();
        let cancellation = self.search_request.start(generation, append, query.clone());
        fetch_browser_pages(
            Arc::clone(&self.api),
            source,
            query,
            cursor,
            page_limit(append, loaded),
            cancellation,
            generation,
        )
    }

    fn next_browser_generation(&mut self) -> u64 {
        self.browser_generation = self.browser_generation.wrapping_add(1);
        self.browser_generation
    }

    fn open_list_loaded(
        &mut self,
        result: Result<PullRequestPage, String>,
        reader: Option<u64>,
    ) -> ActionTask {
        let page = match result {
            Ok(page) => page,
            Err(message) => {
                let limited = self.source.as_ref().is_some_and(|source| {
                    self.api
                        .polling_rate_limit(&source.repository.authority())
                        .is_some()
                });
                self.list_request.paused = limited;
                if limited {
                    self.list_request.arm_catch_up(Instant::now());
                }
                if matches!(self.list, ListState::Ready(_)) {
                    self.list_request.error = Some(message);
                } else {
                    self.list = ListState::Failed(message);
                    self.list_request.error = None;
                }
                return ActionTask::none();
            }
        };
        self.list_cursor = page.next_cursor;
        let mut rows = if self.list_request.appending {
            match std::mem::replace(&mut self.list, ListState::Idle) {
                ListState::Ready(rows) => rows,
                _ => Vec::new(),
            }
        } else {
            Vec::new()
        };
        let read_at = self.list_request.started_at;
        let read = reader.map(|reader| crate::work::Read {
            at_unix_ms: read_at,
            reader,
            checks_at_unix_ms: read_at,
        });
        let incoming: Vec<Arc<PullRequest>> =
            page.pull_requests.into_iter().map(Arc::new).collect();
        if read.is_some() {
            self.observed_reads
                .extend(incoming.iter().map(|pr| (Arc::clone(pr), read)));
        }
        merge_browser_rows(&mut rows, incoming, read_at, reader);
        for row in &mut rows {
            self.pull_requests.show_browser(row);
        }
        self.browser_keys = rows
            .iter()
            .map(ListedPullRequest::pull_request)
            .map(|row| {
                (
                    row.number,
                    (
                        row.title.to_lowercase(),
                        row.author
                            .as_ref()
                            .map_or_else(String::new, |author| author.login.to_lowercase()),
                    ),
                )
            })
            .collect();
        self.list = ListState::Ready(rows);
        self.list_request.read_ms = Some(crate::live_read::now_ms());
        self.list_request.error = None;
        // A partial page cannot establish which PR refs are obsolete.
        if self.list_cursor.is_none() {
            self.prune_fetched_refs()
        } else {
            ActionTask::none()
        }
    }

    fn search_loaded(&mut self, result: Result<PullRequestPage, String>, reader: Option<u64>) {
        let query = std::mem::take(&mut self.search_request.query);
        let page = match result {
            Ok(page) => page,
            Err(message) => {
                let limited = self.source.as_ref().is_some_and(|source| {
                    self.api
                        .polling_rate_limit(&source.repository.authority())
                        .is_some()
                });
                self.search_request.error = Some(message);
                self.search_request.paused = limited;
                if limited {
                    self.search_request.arm_catch_up(Instant::now());
                }
                return;
            }
        };
        let mut rows = match self.search.take() {
            Some(search) if self.search_request.appending && search.query == query => search.rows,
            _ => Vec::new(),
        };
        let read_at = self.search_request.started_at;
        let read = reader.map(|reader| crate::work::Read {
            at_unix_ms: read_at,
            reader,
            checks_at_unix_ms: read_at,
        });
        let incoming: Vec<Arc<PullRequest>> =
            page.pull_requests.into_iter().map(Arc::new).collect();
        if read.is_some() {
            self.observed_reads
                .extend(incoming.iter().map(|pr| (Arc::clone(pr), read)));
        }
        merge_browser_rows(&mut rows, incoming, read_at, reader);
        for row in &mut rows {
            self.pull_requests.show_browser(row);
        }
        self.search = Some(RepositorySearch {
            query,
            rows,
            cursor: page.next_cursor,
        });
        self.search_request.read_ms = Some(crate::live_read::now_ms());
        self.search_request.error = None;
    }

    /// Shows each browser row and any loaded review target as the newest
    /// credential-scoped read the window has seen, while keeping browser
    /// checks tied to the browser's own read and the review target's head tied
    /// to its loaded diff.
    pub fn show_pull_requests(
        &mut self,
        seen: &Arc<crate::pull_request_observations::Observations>,
    ) {
        self.pull_requests.clone_from(seen);
        if let (Some(target), Some(loaded)) = (&mut self.target, &self.loaded_snapshot) {
            let read_at = self.shown_as_of_ms.unwrap_or(self.load_asked_ms);
            if seen.show_target(&mut target.pull_request, loaded.reader, read_at) {
                self.cache_dirty = true;
            }
        }
        if let ListState::Ready(rows) = &mut self.list {
            for row in rows.iter_mut() {
                if seen.show_browser(row) {
                    let pull_request = row.pull_request();
                    self.browser_keys.insert(
                        pull_request.number,
                        (
                            pull_request.title.to_lowercase(),
                            pull_request
                                .author
                                .as_ref()
                                .map_or_else(String::new, |author| author.login.to_lowercase()),
                        ),
                    );
                }
            }
        }
        if let Some(search) = &mut self.search {
            for row in &mut search.rows {
                seen.show_browser(row);
            }
        }
    }

    /// Pull requests read by the browser or open review since the caller last
    /// drained them, paired with their credential-scoped [`crate::work::Read`].
    pub fn take_observed_reads(&mut self) -> Vec<(Arc<PullRequest>, Option<crate::work::Read>)> {
        std::mem::take(&mut self.observed_reads)
    }

    /// Updates the browser's hold clock to at least `now` and returns when
    /// time alone next changes any displayed row's state, checks, or review
    /// request.
    pub fn hold_pull_requests(&mut self, now: u64) -> Option<u64> {
        self.browser_held_at = self.browser_held_at.max(now);
        self.next_browser_lapse(self.browser_held_at)
    }

    fn next_browser_lapse(&self, now: u64) -> Option<u64> {
        let open = match &self.list {
            ListState::Ready(rows) => rows.as_slice(),
            _ => &[],
        };
        let searched = self.search.as_ref().map_or(&[][..], |search| &search.rows);
        open.iter()
            .chain(searched)
            .filter_map(|row| row.lapses_at(now))
            .chain(self.requests.lapses_at(now))
            .min()
    }

    /// One wake for both lists and review requests, even when the window stops
    /// polling GitHub.
    fn hold_browser_pull_requests(&mut self, now: u64) -> ActionTask {
        self.browser_held_at = now;
        let next = self.next_browser_lapse(now);
        if next == self.browser_lapse.as_ref().map(|(at, _)| *at) {
            return ActionTask::none();
        }
        self.browser_lapse = None;
        let Some(at) = next else {
            return ActionTask::none();
        };
        let (task, handle) = cosmic::task::future(async move {
            loop {
                let left = at.saturating_sub(browser_unix_ms());
                if left == 0 {
                    return Action::BrowserLapsed(at);
                }
                // Recheck the wall clock across suspend and clock changes.
                tokio::time::sleep(Duration::from_millis(left.min(60_000))).await;
            }
        })
        .abortable();
        self.browser_lapse = Some((at, handle.abort_on_drop()));
        task
    }

    /// Drops fetched ranges for pull requests the list no longer shows as
    /// open, so closed ones stop pinning their objects. Best effort: a failure
    /// costs disk, not correctness, and the next list retries it.
    fn prune_fetched_refs(&self) -> ActionTask {
        let (Some(source), ListState::Ready(pull_requests)) = (&self.source, &self.list) else {
            return ActionTask::none();
        };
        let mut retain: Vec<u64> = pull_requests
            .iter()
            .map(|row| row.pull_request().number)
            .collect();
        retain.extend(
            self.target
                .as_ref()
                .map(|target| target.pull_request.number),
        );
        prune_fetched_refs(
            self.git.clone(),
            source.worktree.clone(),
            retain,
            self.list_request.cancellation.clone(),
        )
        .discard()
    }

    /// Why pull request `number` didn't open when asked for: the review that
    /// is open has work it can't leave yet.
    pub fn refused(&self, number: u64) -> Option<&str> {
        let open = self.target.as_ref()?.pull_request.number;
        (open != number && self.opening != Some(number))
            .then_some(self.notice.as_deref())
            .flatten()
    }

    /// The lists of a pull request that has just been opened.
    fn name_lists_after(&mut self, number: u64) {
        if let Some(pane) = &self.lists_of {
            self.file_scroll_id = widget::Id::new(format!("{pane}.pull-request.{number}.files"));
            if let Some(description) = &mut self.description {
                description.name_after(&format!("{pane}.pull-request.{number}"));
            }
        }
    }

    fn open(&mut self, target: ReviewTarget) -> ActionTask {
        let number = target.pull_request.number;
        if self.reviews(&target.repository, &target.worktree, number) {
            // The row may know of a commit the review has yet to read.
            return self.reopen(Some(&target.pull_request.head_ref_oid));
        }
        if self.block_discussion_navigation() {
            return ActionTask::none();
        }
        self.reset_target();
        self.leave_issues();
        self.open_error = None;
        if let Some(index) = self.parked_discussions.iter().position(|(saved, _)| {
            saved.repository.same_repository(&target.repository)
                && saved.worktree == target.worktree
                && saved.pull_request.number == number
        }) {
            self.discussion = self.parked_discussions.swap_remove(index).1;
            self.discussion.restyle(self.syntax_theme);
            self.place_threads();
            self.cache_dirty |= self.discussion.has_unwritten_drafts();
        }
        self.target = Some(target);
        self.name_lists_after(number);
        self.last_opened = Some(number);
        self.return_to_viewed();
        self.load = LoadState::Loading;
        self.effects.push(Effect::SelectionChanged(Some(number)));
        if let Some(cache) = self.cache.clone() {
            self.cache_loading = true;
            let generation = self.generation;
            let target = self.target.as_ref().expect("installed target");
            let key = PullRequestKey::new(target.repository.clone(), number);
            return ActionTask::perform(
                async move {
                    let result = tokio::task::spawn_blocking(move || {
                        cache
                            .load(&key.map_err(|error| error.to_string())?)
                            .map(|snapshot| snapshot.map(Arc::new))
                    })
                    .await
                    .unwrap_or_else(|error| Err(error.to_string()));
                    Action::Cached { generation, result }
                },
                |action| action,
            );
        }
        self.start_load()
    }

    /// Whether pull request `number` is open here already, from that
    /// repository's `worktree`.
    fn reviews(&self, repository: &GitHubRepoKey, worktree: &Path, number: u64) -> bool {
        self.target.as_ref().is_some_and(|open| {
            open.repository.same_repository(repository)
                && open.worktree == worktree
                && open.pull_request.number == number
        })
    }

    /// Opens the review that is open already, which keeps its place. It reads
    /// GitHub again only if it couldn't before, or knows another `head`.
    fn reopen(&mut self, head: Option<&str>) -> ActionTask {
        let behind = head.is_some_and(|head| {
            self.target
                .as_ref()
                .is_some_and(|open| open.pull_request.head_ref_oid != head)
        });
        let stale = self.read_error.is_some() && !self.read_is_limited();
        let failed = matches!(self.load, LoadState::Failed(_));
        if ((behind || stale) && !self.refreshing) || failed {
            // Asking again for what failed is the user's own retry.
            self.refresh_mode(stale || failed)
        } else {
            ActionTask::none()
        }
    }

    fn close(&mut self) -> ActionTask {
        if self.block_discussion_navigation() {
            return ActionTask::none();
        }
        let was_open = self.target.is_some();
        self.open_error = None;
        self.reset_target();
        if was_open {
            self.effects.push(Effect::SelectionChanged(None));
        }
        ActionTask::none()
    }

    fn reset_target(&mut self) {
        self.existing_checkout.reset();
        self.cache_loading = false;
        self.cache_dirty = false;
        self.drafts_dirty = false;
        // What still waits is saved without this one.
        self.saves = cache_saves::Saves::default();
        self.saved_review = None;
        self.cache_save_error = None;
        self.cached_viewer = None;
        self.restore_selection = None;
        if let Some(description) = &mut self.description {
            description.clear();
        }
        self.activity.clear();
        self.landing = self
            .description
            .is_none()
            .then_some(description::Landing::LastFile);
        let discussion = std::mem::take(&mut self.discussion);
        if (discussion.has_local_work() || discussion.has_early_text())
            && let Some(target) = self.target.clone()
        {
            self.parked_discussions
                .push((target, discussion.into_draft_state()));
        }
        self.cancellation.cancel();
        self.cancellation = CancellationToken::new();
        self.leave_viewed();
        self.generation = self.generation.wrapping_add(1);
        self.load_generation = 0;
        self.notice_survives_load = None;
        self.last_refresh = None;
        self.load_started = None;
        self.review_read_ms = None;
        self.shown_as_of_ms = None;
        self.review_catch_up_owed = false;
        self.review_catch_up_due = None;
        self.target = None;
        self.opening = None;
        self.load = LoadState::Idle;
        self.refreshing = false;
        self.context = None;
        self.loaded_snapshot = None;
        self.force_conversation = true;
        self.range = None;
        self.files.clear();
        self.updated.clear();
        self.seen = viewed::Seen::default();
        self.comparisons = viewed::Comparisons::default();
        self.opening_waits = false;
        self.mark_wait.end();
        self.show_whole.clear();
        self.pages = file_pages::Pages::default();
        self.file_scroll_id = widget::Id::unique();
        self.reveal_row = None;
        self.files_truncated = false;
        self.rows.clear();
        self.rows_revision = self.rows_revision.wrapping_add(1);
        self.file_tree_cache.borrow_mut().clear();
        self.collapsed_directories.clear();
        // The shell's viewer is showing a file of the review that is going
        // away; left alone it would keep rendering a range nothing owns.
        if self.selected.take().is_some() {
            self.effects.push(Effect::CloseFile);
        }
        self.notice = None;
        self.kept_notice = None;
        self.read_error = None;
    }

    fn refresh(&mut self) -> ActionTask {
        self.refresh_mode(true)
    }

    /// Abandons an in-flight browser read that has hung past
    /// [`crate::live_read::ABANDON_AFTER`], or a review read past
    /// `review_limit`, so Try again re-enables and later cadence ticks can
    /// recover. Returns `(review, list, search)` flags for which reads were
    /// abandoned.
    fn abandon_stuck_reads(&mut self, now: Instant, review_limit: Duration) -> (bool, bool, bool) {
        if self.target.is_some() {
            if (self.refreshing || self.load == LoadState::Loading)
                && self
                    .load_started
                    .is_some_and(|at| now.saturating_duration_since(at) >= review_limit)
            {
                self.cancellation.cancel();
                self.cancellation = CancellationToken::new();
                self.load_generation = self.load_generation.wrapping_add(1);
                self.refreshing = false;
                self.load_started = None;
                self.review_catch_up_owed = false;
                self.review_catch_up_due = None;
                self.last_refresh = Some(now);
                self.pages.hidden_reread = false;
                self.discussion_unread(TIMED_OUT);
                if self.load == LoadState::Loading {
                    self.load = LoadState::Failed(TIMED_OUT.into());
                    self.settle_unloaded_draft_notice();
                } else {
                    self.read_error = Some(TIMED_OUT.into());
                }
                return (true, false, false);
            }
            return (false, false, false);
        }
        let abandoned_list = self.list_request.abandon_if_stuck(now);
        if abandoned_list && !matches!(self.list, ListState::Ready(_)) {
            self.list = ListState::Failed(TIMED_OUT.into());
            self.list_request.error = None;
        }
        let abandoned_search = self.search_request.abandon_if_stuck(now);
        (false, abandoned_list, abandoned_search)
    }

    fn refresh_if_due(&mut self, now: Instant) -> ActionTask {
        let _ = self.abandon_stuck_reads(now, REVIEW_LOAD_LIMIT);
        if self.shows_issues() {
            return self.refresh_issues_if_due(now);
        }
        if self.target.is_none()
            && self.source.as_ref().is_some_and(|source| {
                self.api
                    .polling_ready(&source.repository.authority(), false)
            })
        {
            // Both lists refresh, so a row that closed leaves the
            // local matches as well as the search results.
            let open = if self.list_request.due(now) {
                self.load_open_list(false)
            } else {
                ActionTask::none()
            };
            let search = if self.search_refresh_eligible() && self.search_request.due(now) {
                self.load_search(false)
            } else {
                ActionTask::none()
            };
            return ActionTask::batch([open, search]);
        }
        if self.review_refresh_due(now) {
            self.refresh_mode(false)
        } else {
            ActionTask::none()
        }
    }

    /// Whether the open review is due its automatic read at `now`: idle,
    /// allowed by the host's shared GitHub pacing, and last read at least
    /// [`REVIEW_REFRESH_INTERVAL`] ago (or owed after wake, reconnect, or a
    /// rate-limited read). The cadence and a return to the review both ask,
    /// so neither reads it more often than the other would.
    fn review_refresh_due(&self, now: Instant) -> bool {
        // The previous read's reread of hidden marks goes first.
        let rereading_hidden =
            self.pages.error.is_none() && self.hidden_revalidation_origin().is_some();
        !(self.refreshing || rereading_hidden || self.discussion_is_busy())
            && self.target.as_ref().is_some_and(|target| {
                self.api
                    .polling_ready(&target.repository.authority(), false)
            })
            && ((self.review_catch_up_owed
                && matches!(self.load, LoadState::Ready | LoadState::Failed(_)))
                || self.last_refresh.is_some_and(|last| {
                    now.saturating_duration_since(last) >= REVIEW_REFRESH_INTERVAL
                }))
    }

    /// Reads the review again after a press, behind a notice saying it
    /// changed, so the change itself answers the notice, which stays through
    /// that read. A read already under way does instead.
    fn reload_keeping_notice(&mut self) -> ActionTask {
        let task = if self.refreshing || self.load == LoadState::Loading {
            ActionTask::none()
        } else if self.load == LoadState::Ready
            && !self.discussion_is_busy()
            && self
                .target
                .as_ref()
                .is_some_and(|target| self.api.polling_ready(&target.repository.authority(), true))
        {
            self.refreshing = true;
            self.start_load()
        } else {
            return ActionTask::none();
        };
        self.notice_survives_load = Some(self.load_generation);
        task
    }

    fn refresh_mode(&mut self, manual: bool) -> ActionTask {
        self.force_conversation |= manual;
        self.activity_asked_for |= manual;
        if self.target.is_none() || self.discussion_is_busy() {
            return ActionTask::none();
        }
        if !self.target.as_ref().is_some_and(|target| {
            self.api
                .polling_ready(&target.repository.authority(), manual)
        }) {
            let notice = self
                .target
                .as_ref()
                .and_then(|target| self.api.polling_rate_limit(&target.repository.authority()))
                .map(|limit| limit.to_string());
            if notice.is_some() {
                self.arm_review_catch_up(Instant::now());
            }
            match (&mut self.load, notice) {
                (LoadState::Failed(message), Some(notice)) => *message = notice,
                // Nothing was read that would answer what is said.
                (_, None) if !manual => {}
                (_, notice) => self.notice = notice,
            }
            return ActionTask::none();
        }
        match self.load {
            LoadState::Loading => return ActionTask::none(),
            LoadState::Failed(_) => self.load = LoadState::Loading,
            LoadState::Ready => self.refreshing = true,
            LoadState::Idle => return ActionTask::none(),
        }
        if manual {
            self.notice = None;
        } else {
            self.clear_answered_notice();
        }
        self.start_load()
    }

    fn start_load(&mut self) -> ActionTask {
        let Some(target) = self.target.clone() else {
            return ActionTask::none();
        };
        let now = Instant::now();
        self.last_refresh = Some(now);
        self.load_started = Some(now);
        self.load_asked_ms = crate::live_read::now_ms();
        self.review_catch_up_owed = false;
        self.review_catch_up_due = None;
        self.load_generation = self.load_generation.wrapping_add(1);
        self.pages.hidden_reread = true;
        self.discussion.loading = false;
        self.discussion.ahead = None;
        self.viewed_after_load.clear();
        self.pages.loading = false;
        self.pages.revalidating = None;
        let generation = self.generation;
        let load = self.load_generation;
        let cancellation = self.cancellation.clone();
        let api = Arc::clone(&self.api);
        let git = self.git.clone();
        let previous = self.loaded_snapshot.clone();
        // Nothing the discussion's request needs is in the review's answer.
        let discussion = if self.context.is_none() {
            self.load_discussion_ahead()
        } else {
            ActionTask::none()
        };
        let review = ActionTask::perform(
            async move {
                let result = tokio::task::spawn_blocking(move || {
                    let result = load_review(
                        api.as_ref(),
                        git.as_ref(),
                        &target,
                        previous.as_deref(),
                        &cancellation,
                    );
                    result.map(Arc::new)
                })
                .await
                .unwrap_or_else(|error| Err(format!("review load task failed: {error}")));
                Action::Loaded {
                    generation,
                    load,
                    result,
                }
            },
            |action| action,
        );
        let asked_for = std::mem::take(&mut self.activity_asked_for);
        let activity = self.refresh_activity(asked_for);
        ActionTask::batch([review, discussion, activity])
    }

    /// Installs a load without undoing mutations which were pending or settled
    /// after this refresh started. A subsequent read can reconcile those marks.
    fn adopt(&mut self, loaded: &Loaded) {
        if let Some(target) = &mut self.target {
            self.cache_dirty |= *target.pull_request != loaded.pull_request;
            target.pull_request = Arc::new(loaded.pull_request.clone());
        }
        self.cache_loading = false;
        self.cached_viewer = None;
        if self.notice_survives_load.take() != Some(self.load_generation) {
            self.clear_answered_notice();
        }
        self.read_error = None;
        let previous_files = std::mem::take(&mut self.files);
        // The open file compares against the whole basis, which the base
        // moving under the pull request changes as surely as a new head.
        let basis_changed = self
            .range
            .as_ref()
            .is_some_and(|range| range.basis() != loaded.range.basis());
        let authority_changed = self.context.as_ref().is_none_or(|previous| {
            previous.pull_request_id != loaded.context.pull_request_id
                || previous.head_oid != loaded.context.head_oid
                || previous.base_oid != loaded.context.base_oid
                || previous.viewer != loaded.context.viewer
        });
        // The base branch moving on by itself leaves the files, their marks
        // and the pages these came from as they were.
        let revision = viewed::Revision::of(&loaded.context, &loaded.range);
        let revision_changed = self
            .context
            .as_ref()
            .zip(self.range.as_ref())
            .is_none_or(|(context, range)| viewed::Revision::of(context, range) != revision);
        if revision_changed {
            self.keep_viewed_of(revision);
            self.pages = file_pages::Pages {
                cursor: loaded.next_file_cursor.clone(),
                offset: self.pages.offset,
                height: self.pages.height,
                scroll_seen: std::cell::Cell::new(self.pages.scroll_seen.get()),
                // A new head invalidates all later marks. Hydrate them in the
                // background rather than requiring the reader to scroll first.
                hydrate_all: self.context.is_some(),
                ..Default::default()
            };
        } else {
            // The cursor and completed pages still describe this exact
            // revision. Later marks keep showing until demanded, then only
            // their own page is reread.
            self.pages.loading = false;
            self.pages.revalidating = None;
            self.pages.revalidate.clear();
            self.pages.error = None;
        }
        // The base branch moving on by itself changes neither what is compared
        // nor what was seen.
        let version = viewed::Version::of(&loaded.range);
        // What the open file is compared with was another account's.
        let other_viewer = self.range.is_some() && !self.seen.is_of(&loaded.context.viewer);
        if other_viewer {
            self.show_whole.clear();
        }
        if other_viewer || self.range.as_ref().map(viewed::Version::of) != Some(version) {
            self.updated.clear();
            self.comparisons = viewed::Comparisons::default();
        }
        self.files = join_files(&loaded.entries, &loaded.files);
        if !revision_changed && loaded.next_file_cursor.is_some() && !self.pages.origin.is_empty() {
            for file in &loaded.files.files {
                if let Ok(path) = RepoPath::parse(&file.path) {
                    self.pages.origin.remove(&path);
                }
            }
            if !self.pages.origin.is_empty() {
                let listed: BTreeSet<RepoPath> = self
                    .files
                    .iter()
                    .map(|file| file.entry.path.clone())
                    .collect();
                for file in &previous_files {
                    if !listed.contains(&file.entry.path)
                        && self.pages.origin.contains_key(&file.entry.path)
                    {
                        self.files.push(ReviewFile {
                            entry: file.entry.clone(),
                            viewed: false,
                            sync: ViewedSync::Unknown,
                        });
                    }
                }
            }
        }
        self.keep_seen_of(&loaded.context.viewer);
        self.put_back_refused();
        self.read_marks(&loaded.files.files, &loaded.range);
        self.plan_comparisons(&loaded.range);
        if loaded.next_file_cursor.is_some() {
            let known: BTreeSet<&str> = loaded
                .files
                .files
                .iter()
                .map(|file| file.path.as_str())
                .collect();
            for file in &mut self.files {
                if !known.contains(file.entry.path.display().as_ref()) {
                    file.sync = ViewedSync::Unknown;
                }
            }
        }
        let previous: HashMap<&RepoPath, (bool, ViewedSync)> = previous_files
            .iter()
            .map(|file| (&file.entry.path, (file.viewed, file.sync)))
            .collect();
        let mut verify_later_marks = false;
        for file in &mut self.files {
            if let Some(viewed) = self.viewed.wanted(&file.entry.path) {
                file.viewed = viewed;
                file.sync = ViewedSync::Pending;
            } else if let Some(answered) = self.viewed_after_load.get(&file.entry.path) {
                (file.viewed, file.sync) = *answered;
            } else if !revision_changed
                && let Some((viewed, sync)) = previous.get(&file.entry.path)
                && (*sync == ViewedSync::Pending || file.sync == ViewedSync::Unknown)
            {
                file.viewed = *viewed;
                if *sync == ViewedSync::Unverified && file.sync == ViewedSync::Unknown {
                    // A fresh first page cannot verify an uncertain write on
                    // a later page. Keep its optimistic mark while rereading
                    // pagination, including pages completed before the write.
                    verify_later_marks = true;
                } else {
                    // Settled later marks came from a page read, which
                    // recorded the page to reread now that they may be stale.
                    if file.sync == ViewedSync::Unknown
                        && *sync == ViewedSync::Settled
                        && let Some(origin) = self.pages.origin.get(&file.entry.path)
                    {
                        self.pages
                            .revalidate
                            .insert(file.entry.path.clone(), origin.clone());
                    }
                    file.sync = *sync;
                }
            }
        }
        if verify_later_marks {
            self.pages.cursor = loaded.next_file_cursor.clone();
            self.pages.seen.clear();
            self.pages.error = None;
            self.pages.hydrate_all = true;
        }
        self.cache_dirty |= authority_changed || previous_files != self.files;
        self.files_truncated = loaded.files.truncated;
        self.rebuild_rows();
        self.clear_answered_mark();
        if authority_changed {
            self.authority_revision = self.authority_revision.wrapping_add(1);
        }
        self.context = Some(loaded.context.clone());
        self.claim_drafts(&loaded.context.viewer);
        self.range = Some(loaded.range.clone());
        self.invalidate_stale_existing_checkout();
        self.load = LoadState::Ready;
        self.land();
        if self.files_truncated && self.notice.is_none() {
            self.notice = Some(
                "GitHub listed only part of this pull request; viewed marks past that point are not shown."
                    .into(),
            );
        }
        if let Some(selected) = self.selected.clone() {
            match self.file_index(&selected) {
                Some(index) if basis_changed || other_viewer || self.opening_waits => {
                    self.open_when_compared(index)
                }
                Some(_) => {}
                None => {
                    self.selected = None;
                    self.opening_waits = false;
                    self.effects.push(Effect::CloseFile);
                }
            }
        }
    }

    fn file_index(&self, path: &RepoPath) -> Option<usize> {
        self.files.iter().position(|file| &file.entry.path == path)
    }

    fn rebuild_rows(&mut self) {
        self.rows = tree_rows(&self.files);
        self.rows_revision = self.rows_revision.wrapping_add(1);
        if self.file_list_mode == FileListMode::Flat {
            self.rows.retain(|row| row.file.is_some());
            for row in &mut self.rows {
                row.depth = 0;
                row.label = row.path.display().into_owned().into_boxed_str();
            }
            self.rows.sort_by(|a, b| a.path.cmp(&b.path));
        }
    }

    fn next_unviewed(&mut self) {
        let start = self
            .selected
            .as_ref()
            .and_then(|path| {
                self.rows
                    .iter()
                    .filter_map(|row| row.file)
                    .position(|index| self.files[index].entry.path == *path)
            })
            .map_or(0, |index| index + 1);
        self.select_unviewed(start, Self::step_to_file);
    }

    /// Selects the first file not viewed yet, from the one at `start` in the
    /// displayed ordering, collapsed folders included, and around once. Where
    /// it depends on marks not read yet it asks for those instead. False when
    /// every file that can be is viewed.
    fn select_unviewed(&mut self, start: usize, select: fn(&mut Self, RepoPath)) -> bool {
        let files: Vec<usize> = self.rows.iter().filter_map(|row| row.file).collect();
        let next = (0..files.len())
            .map(|offset| files[(start + offset) % files.len()])
            .find(|index| self.files[*index].is_to_view());
        let Some(index) = next else {
            self.pages.seek_unviewed = false;
            self.pages.wanted = None;
            return false;
        };
        if self.files[index].sync == ViewedSync::Unknown {
            self.pages.wanted = Some(self.files[index].entry.path.clone());
            self.pages.seek_unviewed = true;
            self.pages.error = None;
        } else {
            select(self, self.files[index].entry.path.clone());
        }
        true
    }

    /// Files under a directory, in tree order.
    fn files_under(&self, directory: &RepoPath) -> Vec<usize> {
        let Some(start) = self
            .rows
            .iter()
            .position(|row| row.file.is_none() && &row.path == directory)
        else {
            return Vec::new();
        };
        let depth = self.rows[start].depth;
        self.rows[start + 1..]
            .iter()
            .take_while(|row| row.depth > depth)
            .filter_map(|row| row.file)
            .collect()
    }

    fn select_file(&mut self, path: RepoPath) {
        if let Some(index) = self.show_selected(path) {
            self.emit_open(index);
        }
    }

    /// Goes on to a file from the one being read. What is written there stays
    /// with it, and [`Self::notice`] leads back to it.
    fn step_to_file(&mut self, path: RepoPath) {
        if self.selected.as_ref() != Some(&path) {
            self.close_unwritten_comment();
        }
        self.select_file(path);
    }

    /// Goes on to a file nobody has just asked for.
    fn go_on_to_file(&mut self, path: RepoPath) {
        if let Some(index) = self.show_selected(path) {
            self.open_when_compared(index);
        }
    }

    fn show_selected(&mut self, path: RepoPath) -> Option<usize> {
        let index = self.file_index(&path)?;
        self.collapsed_directories
            .retain(|directory| !path.as_path().starts_with(directory.as_path()));
        self.pages.seek_unviewed = false;
        self.pages.wanted = None;
        self.landing = None;
        self.mark_wait.end();
        self.discussion.focus_waits = false;
        self.discussion.settling = None;
        self.discussion.focus_failed = false;
        self.selected = Some(path);
        if matches!(
            self.notice.as_deref(),
            Some(
                NOT_UNDER_REVIEW
                    | NO_FILE_OPEN
                    | UNSAVED_EDITS
                    | EDITS_SAVING
                    | SAVE_UNCONFIRMED
                    | viewed::STILL_READ
            )
        ) {
            self.notice = None;
        }
        self.reveal_selected_file();
        self.cache_dirty = true;
        Some(index)
    }

    fn emit_open(&mut self, index: usize) {
        self.opening_waits = false;
        self.mark_wait.end();
        let Some(range) = &self.range else {
            return;
        };
        let file = &self.files[index];
        let path = file.entry.path.clone();
        let since = self
            .viewed_head(file)
            .filter(|_| !self.show_whole.contains(&path));
        self.effects.push(match since {
            Some(viewed) => Effect::OpenFile {
                path,
                // It had this name when it was viewed.
                old_path: None,
                basis: DiffBasis::PullRequestSince {
                    number: range.number,
                    head: range.head.clone(),
                    viewed: viewed.clone(),
                },
            },
            None => Effect::OpenFile {
                path,
                old_path: file.entry.old_path.clone(),
                basis: range.basis(),
            },
        });
    }

    fn reveal_selected_file(&mut self) {
        let Some(selected) = &self.selected else {
            return;
        };
        let (_, displayed) = self.cached_file_tree();
        let Some(position) = displayed
            .iter()
            .position(|index| self.rows[*index].path == *selected)
        else {
            return;
        };
        self.reveal_row = Some((position, self.rows[displayed[position]].depth));
    }

    /// Moves the selection through the tree's file rows. With nothing
    /// selected, forward selects the first file and backward the last, unless
    /// that is the description, which comes before the first.
    fn step_file(&mut self, direction: isize) {
        if direction < 0 && self.shows_description() {
            return;
        }
        if self.files.is_empty() {
            return;
        }
        let current = self
            .selected
            .as_ref()
            .and_then(|path| self.file_index(path));
        let Some(index) = self.file_beside(current, direction > 0) else {
            if direction < 0 && self.description.is_some() {
                self.leave_file();
            }
            return;
        };
        if self.selected.as_ref() == Some(&self.files[index].entry.path) {
            return;
        }
        self.step_to_file(self.files[index].entry.path.clone());
    }

    /// The file after `current` in the tree, or with `forward` false the one
    /// before, past the viewed ones while those are hidden. With no `current`,
    /// the first or the last.
    fn file_beside(&self, current: Option<usize>, forward: bool) -> Option<usize> {
        let files: Vec<usize> = self.rows.iter().filter_map(|row| row.file).collect();
        let current = current.and_then(|current| files.iter().position(|index| *index == current));
        let visible = |index: &&usize| !self.hide_viewed || !self.files[**index].viewed;
        let next = if forward {
            files
                .iter()
                .skip(current.map_or(0, |position| position + 1))
                .find(visible)
        } else {
            files[..current.unwrap_or(files.len())]
                .iter()
                .rev()
                .find(visible)
        };
        next.copied()
    }

    /// The header row: what became of the pull request under review, and the
    /// controls that act on it as a whole. It keeps the height of the toolbar
    /// beside it, so the number and title, which need more room than a
    /// toolbar row has, read together in [`Self::summary`] beneath it instead
    /// of being elided to a few letters between the controls. While the pull
    /// request is being looked up, its number shows here, and it can be
    /// closed or opened on GitHub.
    pub fn header<'a>(&'a self, modal_open: bool, preparing_checkout: bool) -> Element<'a, Action> {
        let Some((repository, number)) = self.subject() else {
            return widget::Space::new().into();
        };
        let pull_request = self.target.as_ref().map(|target| &*target.pull_request);
        let state = pull_request.and_then(WorktreePullRequestState::from_github);
        let icon = state.unwrap_or(WorktreePullRequestState::Open).icon();
        let kind = state.map_or_else(
            || "Pull request".to_owned(),
            |state| format!("{} pull request", state.label()),
        );
        let tone = design::Tone::Themed(
            state.map_or(design::muted_icon_color, WorktreePullRequestState::tone),
        );
        let tip = format!(
            "{kind} #{number} in {}/{}",
            repository.owner, repository.name
        );
        // The state alone fits a narrow list column whole, and what it is the
        // state of stands beneath it.
        let named = match state {
            Some(state) => state.label().to_owned(),
            None if pull_request.is_some() => kind,
            None => format!("#{number}"),
        };
        let identity = crate::interaction::tooltip(
            widget::row::with_children(vec![
                widget::icon::icon(icon.handle())
                    .size(ROW_ICON_SIZE)
                    .class(cosmic::theme::Svg::Custom(std::rc::Rc::new(move |theme| {
                        cosmic::iced::widget::svg::Style {
                            color: Some(tone.resolve(theme)),
                        }
                    })))
                    .into(),
                crate::ui_controls::FadeText::heading(named)
                    .width(Length::Fill)
                    .into(),
            ])
            .spacing(space::S)
            .align_y(Alignment::Center)
            .width(Length::Fill),
            tip,
        );
        widget::row::with_children(vec![
            self.back_control(modal_open),
            identity,
            self.reading_slot(),
            self.header_controls(false, modal_open, preparing_checkout),
        ])
        .spacing(space::S)
        .align_y(Alignment::Center)
        // The glyphs of its first and last buttons stand on the lines beneath.
        .padding(Padding::from([0.0, list::GUTTER + list::BUTTON_INSET]))
        .height(design::HEADER_CONTENT_HEIGHT)
        .width(Length::Fill)
        .into()
    }

    fn back_control(&self, modal_open: bool) -> Element<'_, Action> {
        icon_button(Icon::ChevronLeft, "Back to pull requests")
            .on_press_maybe((!modal_open).then_some(Action::Close))
            .into()
    }

    /// Turns while the review is read. It reads itself again on its own, so
    /// there is no control for it. The slot is permanent: mounting it only
    /// while busy would move the named controls after it by an index, and iced
    /// reconciles named children by the index their name held last frame.
    fn reading_slot(&self) -> Element<'_, Action> {
        widget::container(if self.is_reading() {
            crate::ui_controls::activity_spinner(14.0, design::muted_icon_color)
        } else {
            widget::Space::new().into()
        })
        .center(Length::Fixed(f32::from(ROW_ICON_SIZE)))
        .into()
    }

    /// The menu of what else can be done with the pull request, which also has
    /// the description's sections where `with_sections`, and its page on
    /// GitHub.
    fn header_controls(
        &self,
        with_sections: bool,
        modal_open: bool,
        preparing_checkout: bool,
    ) -> Element<'_, Action> {
        let page = match &self.target {
            Some(target) => Some(target.pull_request.url.clone()),
            None => self.subject().and_then(|(repository, number)| {
                Url::parse(&repository.pull_request_url(number)).ok()
            }),
        };
        crate::ui_controls::toolbar_actions(vec![
            self.more_control(with_sections, modal_open, preparing_checkout),
            icon_button(Icon::PopOut, "Open on GitHub")
                .on_press_maybe(page.filter(|_| !modal_open).map(Action::OpenUrl))
                .into(),
        ])
    }

    /// Whether the pull request is being looked up or read.
    fn is_reading(&self) -> bool {
        self.opening.is_some() || self.refreshing || self.load == LoadState::Loading
    }

    /// What is under review, in full: the number and title given the room to
    /// wrap, who proposes merging which branch into which, and the review
    /// entry point.
    pub fn summary<'a>(&'a self, modal_open: bool) -> Element<'a, Action> {
        let Some(target) = &self.target else {
            return widget::container(design::caption("Loading pull request"))
                .padding(Padding::from([space::M, list::icon_x()]))
                .width(Length::Fill)
                .into();
        };
        let pull_request = &target.pull_request;
        let name = format!("#{} {}", pull_request.number, pull_request.title);
        let title = crate::interaction::tooltip(
            crate::ui_controls::FadeText::heading(name.clone())
                .lines(SUMMARY_TITLE_LINES)
                .width(Length::Fill),
            name,
        );
        let branches = format!(
            "{} ← {}",
            pull_request.base_ref_name, pull_request.head_ref_name
        );
        let detail = match &pull_request.author {
            Some(author) => format!("{} · {branches}", author.login),
            None => branches,
        };
        let mut rows = vec![
            title,
            crate::interaction::tooltip(
                crate::ui_controls::FadeText::caption(detail.clone()).width(Length::Fill),
                detail,
            ),
        ];
        rows.extend(self.cached_note());
        if !self.never_loaded() {
            rows.push(
                widget::row::with_capacity(3)
                    .push(
                        crate::ui_controls::FadeText::caption(self.progress_label())
                            .width(Length::Fill),
                    )
                    .push_maybe(self.merge_control(modal_open))
                    .push(self.review_control(modal_open))
                    .spacing(space::S)
                    .align_y(Alignment::Center)
                    .padding(Padding {
                        top: space::S,
                        ..Padding::ZERO
                    })
                    .into(),
            );
            rows.extend(self.merge_notes());
        }
        rows.extend(self.steward_note());
        if let Some(confirmation) = self.existing_checkout_view(modal_open) {
            rows.push(confirmation);
        }
        widget::column::with_children(rows)
            .spacing(space::XS)
            .padding(Padding::from([space::M, list::icon_x()]))
            .width(Length::Fill)
            .into()
    }

    /// Says that what shows is a kept copy, and whose.
    fn cached_note(&self) -> Option<Element<'_, Action>> {
        self.cached_viewer.as_ref().map(|viewer| {
            design::caption(format!("Cached for {viewer} · read only"))
                .wrapping(iced::widget::text::Wrapping::Word)
                .into()
        })
    }

    /// Whether nothing of it can be counted, merged or reviewed, as it never
    /// loaded.
    fn never_loaded(&self) -> bool {
        matches!(self.load, LoadState::Failed(_))
            && self.files.is_empty()
            && !self.has_discussion_authority()
            && self.pending_count() == 0
    }

    /// Viewed files over all files.
    pub fn progress(&self) -> (usize, usize) {
        (
            self.files.iter().filter(|file| file.viewed).count(),
            self.files.len(),
        )
    }

    /// How far the review has come, or why there is nothing to count yet.
    fn progress_label(&self) -> String {
        match self.progress() {
            (_, 0) if self.load == LoadState::Loading => "Loading files".to_owned(),
            (_, 0) if self.load != LoadState::Ready => String::new(),
            (_, 0) => "No files".to_owned(),
            (viewed, total) => format!("{viewed} of {total} viewed"),
        }
    }

    /// The notice slot: a load failure, a refused mark, or nothing.
    ///
    /// Always an element, empty when there is nothing to say. The file rows
    /// beneath it are named, and a notice that appeared as a new child would
    /// shift them by an index under a click already in flight.
    pub fn notice(&self, modal_open: bool) -> Element<'_, Action> {
        widget::column::with_capacity(4)
            .push_maybe(self.discussion_notice(modal_open))
            .push_maybe(self.cancelled_notice(modal_open))
            .push_maybe(self.unsaved_draft_reason().map(|reason| {
                // This row says what a refused press would, with the reason.
                let held = if self.held_by_unsaved_draft() {
                    ", so this review has to stay open"
                } else {
                    ""
                };
                Self::notice_row(
                    Cow::Owned(format!(
                        "Your review draft couldn't be saved{held}. {reason}"
                    )),
                    Live::Polite,
                    crate::ui_controls::button::quiet("Retry saving draft")
                        .on_press_maybe((!modal_open).then(|| self.fenced(Action::RetryCacheSave))),
                )
            }))
            .push(self.pane_notice(modal_open))
            .width(Length::Fill)
            .into()
    }

    /// What the pane says beneath the header of a pull request that is still
    /// being looked up. The list says why a lookup failed.
    pub fn opening_page(&self) -> Option<Element<'_, Action>> {
        self.opening.map(|number| {
            crate::ui_controls::placeholder(format!("Loading #{number}"))
                .icon(Icon::PullRequest)
                .into()
        })
    }

    /// Whether a rate limit holds every read of the open pull request until
    /// it lifts, when the review is read again on its own.
    fn read_is_limited(&self) -> bool {
        self.target.as_ref().is_some_and(|target| {
            self.api
                .polling_rate_limit(&target.repository.authority())
                .is_some()
        })
    }

    /// Looks pull request `number` up again, as long as the pane still lists
    /// what it does now.
    fn open_again(&self, number: u64) -> Action {
        Action::BrowserFenced {
            generation: self.browser_generation,
            action: Box::new(Action::OpenNumber(number)),
        }
    }

    /// The page on GitHub of the listed repository's pull request `number`.
    fn page_of(&self, number: u64) -> Option<Url> {
        let source = self.source.as_ref()?;
        Url::parse(&source.repository.pull_request_url(number)).ok()
    }

    fn pane_notice(&self, modal_open: bool) -> Element<'_, Action> {
        let retry = if self.refreshing || self.load == LoadState::Loading {
            crate::live_read::Retry::Trying
        } else if modal_open {
            crate::live_read::Retry::Blocked
        } else {
            crate::live_read::Retry::Ready(Action::Refresh)
        };
        let failure = match (&self.load, &self.read_error) {
            (LoadState::Failed(message), _) if message == PULL_REQUEST_MISSING => {
                Some(message.clone())
            }
            (LoadState::Failed(message), _) => {
                Some(format!("Couldn’t load this pull request. {message}"))
            }
            (LoadState::Ready, Some(message)) => Some(crate::live_read::stale_text(
                "this pull request",
                self.review_read_ms,
                crate::live_read::now_ms(),
                message,
            )),
            _ => None,
        };
        // How long ago the last read was is reworded every minute.
        let live = if matches!(self.load, LoadState::Failed(_)) {
            Live::Polite
        } else {
            Live::Off
        };
        let rows: Vec<Element<'_, Action>> = failure
            .map(|message| {
                let caption = Cow::Owned(message);
                // The reason says when a rate limit lifts.
                if self.read_is_limited() {
                    Self::notice_row(caption, live, widget::Space::new())
                } else {
                    Self::notice_row(
                        caption,
                        live,
                        crate::ui_controls::button::quiet(retry.label())
                            .on_press_maybe(retry.action()),
                    )
                }
            })
            .into_iter()
            .chain(
                self.notice
                    .as_deref()
                    .filter(|_| !matches!(self.load, LoadState::Failed(_)))
                    .filter(|_| {
                        !(self.held_by_unsaved_draft() && self.unsaved_draft_reason().is_some())
                    })
                    .map(|notice| {
                        Self::notice_row(
                            Cow::Borrowed(notice),
                            Live::Polite,
                            icon_button(Icon::Close, "Dismiss")
                                .on_press_maybe((!modal_open).then_some(Action::DismissNotice)),
                        )
                    }),
            )
            .collect();
        if rows.is_empty() {
            return widget::container(widget::Space::new())
                .width(Length::Fill)
                .into();
        }
        widget::column::with_children(rows)
            .width(Length::Fill)
            .into()
    }

    /// `live` says it aloud when it appears: it tells what became of something
    /// sent from elsewhere.
    fn notice_row<'a>(
        message: Cow<'a, str>,
        live: Live,
        action: impl Into<Element<'a, Action>>,
    ) -> Element<'a, Action> {
        widget::container(
            widget::row::with_children(vec![
                design::caption(message)
                    .live(live)
                    .wrapping(iced::widget::text::Wrapping::Word)
                    .width(Length::Fill)
                    .into(),
                action.into(),
            ])
            .align_y(Alignment::Center)
            .spacing(space::S)
            .padding(Padding::from([space::XS, list::icon_x()])),
        )
        .width(Length::Fill)
        .into()
    }

    /// The file tree with a viewed mark per file and a tri-state mark per
    /// directory. Folders start open and may be folded independently. Beneath
    /// it, where it moves no row, is the way to a comment left half written.
    ///
    /// `room` is the [`Self::draft_room`] of what is shown beside it, and
    /// `chords` are the shell's bindings for the review's commands, which the
    /// controls that run them show in their tooltips.
    pub fn file_list(
        &self,
        modal_open: bool,
        room: crate::repository_widget::CommentRoom,
        chords: &crate::shortcut_hints::EditorChords,
    ) -> Element<'_, Action> {
        let toggle_viewed = chords.toggle_viewed.clone();
        let list: Element<'_, Action> = crate::ui_controls::responsive(move |size| {
            self.file_scrollable(modal_open, size.height, toggle_viewed.as_deref())
        })
        .into();
        let (mode_icon, mode_label, next_mode) = match self.file_list_mode {
            FileListMode::Tree => (Icon::List, "View as list", FileListMode::Flat),
            FileListMode::Flat => (Icon::Tree, "View as tree", FileListMode::Tree),
        };
        let controls = crate::ui_controls::toolbar_actions(vec![
            icon_button(mode_icon, mode_label)
                .on_press_maybe((!modal_open).then_some(Action::SetFileListMode(next_mode)))
                .into(),
            icon_button(
                Icon::Filter,
                if self.hide_viewed {
                    "Show viewed files"
                } else {
                    "Hide viewed files"
                },
            )
            .selected(self.hide_viewed)
            .on_press_maybe((!modal_open).then_some(Action::ToggleHideViewed))
            .into(),
            icon_button(Icon::ChevronRight, "Next unviewed file")
                .chord(chords.next_unviewed.clone())
                .on_press_maybe(
                    (!modal_open && self.files.iter().any(ReviewFile::is_to_view))
                        .then_some(Action::NextUnviewed),
                )
                .into(),
        ]);
        // Nothing is counted before the files are known.
        let progress = match self.progress() {
            (_, 0) if self.load != LoadState::Ready => String::new(),
            (viewed, total) => format!("{viewed} of {total} viewed"),
        };
        let toolbar = widget::row::with_children(vec![
            design::caption(progress).width(Length::Fill).into(),
            controls,
        ])
        .align_y(Alignment::Center)
        .padding(
            Padding::ZERO
                .left(list::icon_x())
                .right(list::GUTTER + list::BUTTON_INSET),
        );
        let count = |sync: ViewedSync| self.files.iter().filter(|file| file.sync == sync).count();
        let unknown = count(ViewedSync::Unknown);
        // Keep the scrollable in a stable child slot when pagination finishes
        // or fails. Moving it within the column discards its scroll state.
        let mut status = Vec::new();
        if let Some(updated) = self.updated_notice() {
            status.push(design::caption(updated).into());
        }
        match unknown {
            0 => {}
            1 => status.push(design::caption("1 viewed state not loaded").into()),
            unknown => {
                status.push(design::caption(format!("{unknown} viewed states not loaded")).into());
            }
        }
        match count(ViewedSync::Unlisted) {
            0 => {}
            1 => status.push(
                design::caption("GitHub doesn’t list 1 file, so it can’t be marked viewed").into(),
            ),
            unlisted => status.push(
                design::caption(format!(
                    "GitHub doesn’t list {unlisted} files, so they can’t be marked viewed"
                ))
                .into(),
            ),
        }
        if let Some(error) = &self.pages.error {
            status.push(design::caption(error).into());
        }
        // A failed reread can follow completed pagination.
        if self.pages.cursor.is_some() || self.pages.error.is_some() {
            status.push(
                crate::ui_controls::button::quiet("Load more viewed states")
                    .instead("Loading viewed states…", self.pages.loading)
                    .instead("Retry viewed states", self.pages.error.is_some())
                    .on_press_maybe(
                        (!self.pages.loading && !modal_open)
                            .then_some(Action::FilePage(file_pages::PageAction::More)),
                    )
                    .into(),
            );
        }
        widget::column::with_capacity(5)
            .push(toolbar)
            .push(
                widget::container(widget::column::with_children(status))
                    .padding([0.0, list::icon_x()]),
            )
            .push(list)
            .push_maybe(self.left_draft_notice(modal_open, room))
            .width(Length::Fill)
            .height(Length::Fill)
            .into()
    }

    fn clamp_file_viewport(&mut self) {
        let (_, displayed) = self.cached_file_tree();
        let max_scroll =
            (displayed.len() as f32 * design::DENSE_ROW_HEIGHT - self.pages.height).max(0.0);
        if self.pages.offset > max_scroll {
            self.pages.offset = max_scroll;
        }
        if let Some(seen) = self.pages.scroll_seen.get()
            && seen > max_scroll
        {
            self.pages.scroll_seen.set(Some(max_scroll));
        }
    }

    fn cached_file_tree(&self) -> (Arc<[Tally]>, Arc<[usize]>) {
        let key = FileTreeCacheKey {
            rows_revision: self.rows_revision,
            rows_ptr: self.rows.as_ptr() as usize,
            rows_len: self.rows.len(),
            files_ptr: self.files.as_ptr() as usize,
            files_len: self.files.len(),
            file_states: file_states_digest(&self.files),
            hide_viewed: self.hide_viewed,
            file_list_mode: self.file_list_mode,
        };
        let mut cache = self.file_tree_cache.borrow_mut();
        if let Some(entry) = cache.entry.as_ref()
            && entry.key == key
            && entry.collapsed == self.collapsed_directories
        {
            return (Arc::clone(&entry.tallies), Arc::clone(&entry.displayed));
        }
        let tallies: Arc<[Tally]> = directory_tallies(&self.rows, &self.files).into();
        let displayed: Arc<[usize]> = self.displayed_file_rows(&tallies).into();
        #[cfg(test)]
        {
            cache.builds += 1;
        }
        cache.entry = Some(FileTreeCacheEntry {
            key,
            collapsed: self.collapsed_directories.clone(),
            tallies: Arc::clone(&tallies),
            displayed: Arc::clone(&displayed),
        });
        (tallies, displayed)
    }

    fn displayed_file_rows(&self, tallies: &[Tally]) -> Vec<usize> {
        visible_review_rows(&self.rows, &self.collapsed_directories)
            .filter(|(index, row)| {
                !self.hide_viewed
                    || match row.file {
                        Some(file) => !self.files[file].viewed,
                        None => tallies[*index].viewed != tallies[*index].total,
                    }
            })
            .map(|(index, _)| index)
            .collect()
    }

    /// Names `row` in the file list, so the keyboard stays on it as files
    /// come and go; see [`retain_row_focus`].
    fn row_mark(&self, row: &Row) -> RowMark {
        RowMark {
            scope: self.generation,
            list: 0,
            group: 0,
            kind: match row.file {
                Some(_) => RowKind::Item,
                None => RowKind::Folder,
            },
            key: mark_hash(&row.path),
            control: 0,
        }
    }

    /// Gives the keyboard to the row of the file shown, or to the nearest
    /// folder around it that is listed. `None` while neither is.
    pub fn focus_file_row<T: Send + 'static>(&mut self) -> Option<iced::Task<T>> {
        let selected = self.selected.as_ref()?;
        let at = self.rows.iter().position(|row| row.path == *selected)?;
        let (_, displayed) = self.cached_file_tree();
        // Backward, each row less deep than the last is the folder around it.
        let mut depth = usize::MAX;
        let position = (0..=at)
            .rev()
            .filter(|index| {
                let around = self.rows[*index].depth < depth;
                if around {
                    depth = self.rows[*index].depth;
                }
                around
            })
            .find_map(|index| displayed.iter().position(|shown| *shown == index))?;
        let row = &self.rows[displayed[position]];
        let wanted = vec![self.row_mark(row)];
        // Only rows near the view are drawn, and the list may have been
        // scrolled away from this one since.
        self.pages.offset = file_pages::reveal_offset(
            position,
            row.depth,
            space::XS,
            self.pages.offset,
            self.pages.height,
            displayed.len() as f32 * design::DENSE_ROW_HEIGHT,
        );
        Some(focus_row(Some(self.file_scroll_id.clone()), wanted))
    }

    fn file_scrollable(
        &self,
        modal_open: bool,
        height: f32,
        toggle_viewed: Option<&str>,
    ) -> Element<'_, Action> {
        let (tallies, displayed) = self.cached_file_tree();
        let mut rows: Vec<crate::sticky_tree::Row<'_, Action>> = Vec::new();
        let window = file_pages::window_rows(&self.rows, &displayed, self.pages.offset, height);
        let draft = self.draft_path();
        let mut previous = 0;
        for position in window {
            let index = displayed[position];
            let row = &self.rows[index];
            if position > previous {
                rows.push(crate::sticky_tree::Row {
                    depth: row.depth,
                    directory: false,
                    element: widget::Space::new()
                        .height(Length::Fixed(
                            (position - previous) as f32 * design::DENSE_ROW_HEIGHT,
                        ))
                        .into(),
                });
            }
            previous = position + 1;
            let element = match row.file {
                Some(file) => self.file_row(
                    row,
                    &self.files[file],
                    draft.is_some() && draft == row.path.as_path().to_str(),
                    modal_open,
                    toggle_viewed,
                ),
                None => self.directory_row(row, tallies[index], modal_open),
            };
            rows.push(crate::sticky_tree::Row {
                depth: row.depth,
                directory: row.file.is_none(),
                element,
            });
        }
        if previous < displayed.len() {
            rows.push(crate::sticky_tree::Row {
                depth: 0,
                directory: false,
                element: widget::Space::new()
                    .height(Length::Fixed(
                        (displayed.len() - previous) as f32 * design::DENSE_ROW_HEIGHT,
                    ))
                    .into(),
            });
        }
        if rows.is_empty() {
            let message = match &self.load {
                LoadState::Loading => "",
                LoadState::Ready if self.hide_viewed && !self.files.is_empty() => {
                    "All files viewed."
                }
                LoadState::Ready => "This pull request changes no files.",
                LoadState::Idle | LoadState::Failed(_) => "",
            };
            if !message.is_empty() {
                rows.push(crate::sticky_tree::Row {
                    depth: 0,
                    directory: false,
                    element: widget::container(design::caption(message))
                        .padding(Padding::from([space::S, list::INSET]))
                        .into(),
                });
            }
        }
        let count = displayed.len();
        let list = crate::interaction::report_scroll_when(
            widget::scrollable(
                widget::container(crate::sticky_tree::rows(rows, design::DENSE_ROW_HEIGHT))
                    .padding(design::list::scroll_padding(space::XS))
                    .width(Length::Fill),
            )
            .id(self.file_scroll_id.clone())
            .width(Length::Fill)
            .height(Length::Fill),
            (self.pages.offset, self.pages.height),
            &self.pages.scroll_seen,
            move |now, known| file_pages::rebuilds(now, known, count),
            |offset, height| Action::FilePage(file_pages::PageAction::Viewport { offset, height }),
        );
        keyboard_list(retain_row_focus(list, !modal_open, None), !modal_open)
    }

    fn file_row<'a>(
        &'a self,
        row: &'a Row,
        file: &'a ReviewFile,
        draft: bool,
        modal_open: bool,
        toggle_viewed: Option<&str>,
    ) -> Element<'a, Action> {
        let selected = self.selected.as_ref() == Some(&row.path);
        let counts = line_change_counts(file.entry.added_lines, file.entry.removed_lines);
        let updated = self.updated_since_viewed(file);
        let (comments, unresolved) = self.discussion_counts(&row.path.display());
        let talks = (comments > 0).then(|| {
            let mut talks = tallied(comments as u64, "comment");
            if unresolved > 0 {
                talks.push_str(", ");
                talks.push_str(&tallied(unresolved as u64, "unresolved thread"));
            }
            talks
        });
        // The name is what tells the rows apart, so what stands after it says
        // less where they don't fit side by side. What is left out is in the
        // tooltip of the change's letter, which always shows.
        let trail = |marks: Marks, lines: bool, talk: bool| -> Element<'a, Action> {
            let mut parts: Vec<Element<'a, Action>> = Vec::with_capacity(5);
            let mut mark = |there: bool, word: &'static str, glyph: Icon, says: &'static str| {
                let shown: Element<'a, Action> = match marks {
                    Marks::Words => design::caption(word).into(),
                    Marks::Glyphs => {
                        crate::ui_controls::passive_icon(glyph, design::COMPACT_ICON_SIZE)
                    }
                    Marks::None => return,
                };
                if there {
                    parts.push(row_tip(shown, says));
                }
            };
            mark(draft, "Draft", Icon::Edit, UNSENT_HERE);
            mark(updated, "Updated", Icon::Changes, CHANGED_SINCE);
            let unmarked = matches!(marks, Marks::None);
            let left_out: Vec<&str> = [
                (draft && unmarked).then_some(UNSENT_HERE),
                (updated && unmarked).then_some(CHANGED_SINCE),
                (!lines && !counts.is_empty()).then_some(counts.as_str()),
                talks.as_deref().filter(|_| !talk),
            ]
            .into_iter()
            .flatten()
            .collect();
            if let Some(letter) = change_letter(&file.entry.kind) {
                let letter = design::caption(letter).class(cosmic::theme::Text::Custom(
                    change_text_style(&file.entry.kind),
                ));
                parts.push(if left_out.is_empty() {
                    letter.into()
                } else {
                    row_tip(letter, left_out.join("\n"))
                });
            }
            if lines && !counts.is_empty() {
                parts.push(crate::ui_controls::change_counts(&counts));
            }
            if let Some(talks) = talks.as_ref().filter(|_| talk) {
                parts.push(row_tip(
                    design::caption(if unresolved > 0 {
                        format!("{comments} · {unresolved} open")
                    } else {
                        format!("{comments}")
                    }),
                    talks.clone(),
                ));
            }
            widget::row::with_children(parts)
                .spacing(space::S)
                .align_y(Alignment::Center)
                .into()
        };
        let marked = draft || updated;
        let has_counts = !counts.is_empty();
        let mut trails = Vec::with_capacity(6);
        if marked {
            trails.push(trail(Marks::Words, true, true));
        }
        trails.push(trail(Marks::Glyphs, true, true));
        if has_counts {
            trails.push(trail(Marks::Glyphs, false, true));
        }
        if comments > 0 {
            trails.push(trail(Marks::Glyphs, false, false));
        }
        if marked {
            trails.push(trail(Marks::None, false, false));
        }
        if marked || comments > 0 {
            // A name that is cut either way costs the row none of them.
            trails.push(trail(Marks::Glyphs, false, true));
        }
        let mark = self.row_mark(row);
        let known = !matches!(file.sync, ViewedSync::Unknown | ViewedSync::Unlisted);
        let viewed = viewed_control(
            &row.path,
            known.then(|| file.viewed.into()),
            match (file.sync, file.viewed) {
                (ViewedSync::Unknown, _) => "Viewed state not loaded",
                (ViewedSync::Unlisted, _) => viewed::UNLISTED,
                (_, false) => "Mark viewed",
                (_, true) => "Mark not viewed",
            },
            // The shortcut marks the file the review shows.
            toggle_viewed.filter(|_| selected),
            // A mark on its way to GitHub already shows where it is going, so
            // it isn't dimmed until it is there.
            (self.context.is_some() && !modal_open)
                .then(|| self.fenced(Action::ToggleViewed(row.path.clone()))),
        );
        let viewed = marked_control(viewed, mark.control(1));
        let name = crate::ui_controls::file_label(&*row.label).width(Length::Fill);
        let name: Element<'a, Action> = if file.viewed {
            name.class(cosmic::theme::Text::Custom(design::muted_text))
                .into()
        } else {
            name.into()
        };
        let content = file_line(
            row.depth,
            crate::file_icon::icon(row.path.as_path()),
            widget::row::with_children(vec![
                crate::ui_controls::yielding_to(
                    name,
                    crate::ui_controls::file_name_room(&row.label),
                    trails,
                    space::XS,
                ),
                viewed,
            ])
            .spacing(space::S)
            .align_y(Alignment::Center),
        )
        .height(Length::Fill);
        // Whatever the row has room to show.
        let changed = |lines: Option<u64>, how: &str| {
            let lines = lines.filter(|lines| *lines > 0)?;
            Some(format!("{} {how}", tallied(lines, "line")))
        };
        let says = [
            Some(format!("Review {}", row.path.display())),
            change_word(&file.entry.kind).map(str::to_owned),
            changed(file.entry.added_lines, "added"),
            changed(file.entry.removed_lines, "removed"),
            talks,
            draft.then(|| "your comment here isn't sent yet".to_owned()),
            updated.then(|| "changed since you viewed it".to_owned()),
        ];
        let says: Vec<String> = says.into_iter().flatten().collect();
        row_button(row_content(content, mark))
            .class(sidebar_button_style(selected))
            .name(says.join(", "))
            .selected(selected)
            .on_press_maybe((!modal_open).then(|| Action::SelectFile(row.path.clone())))
            .into()
    }

    fn directory_row<'a>(
        &'a self,
        row: &'a Row,
        tally: Tally,
        modal_open: bool,
    ) -> Element<'a, Action> {
        // The files GitHub lists are the ones the folder's mark is for.
        let total = tally.total - tally.unlisted;
        let markable = tally.unknown == 0 && total > 0;
        let state = markable.then(|| CheckState::of(tally.viewed, total));
        let all_viewed = state == Some(CheckState::Checked);
        let collapsed = is_folded(&self.collapsed_directories, &row.path, &row.innermost);
        let content = file_line(
            row.depth,
            crate::file_icon::folder(!collapsed),
            crate::ui_controls::file_label(&*row.label).width(Length::Fill),
        )
        // The list reveals the row by the bounds of what it marks.
        .height(Length::Fill);
        let mark = self.row_mark(row);
        let folder = row_button(row_content(content, mark))
            .class(pinning_row_style(false))
            .name(format!(
                "{} folder {}",
                if collapsed { "Expand" } else { "Collapse" },
                row.innermost.display()
            ))
            .on_press_maybe((!modal_open).then(|| Action::ToggleDirectory(row.path.clone())));
        let viewed_mark = viewed_control(
            &row.innermost,
            state,
            if all_viewed {
                "Mark folder not viewed"
            } else {
                "Mark folder viewed"
            },
            None,
            (self.context.is_some() && !modal_open && markable).then(|| {
                self.fenced(Action::SetDirectoryViewed {
                    directory: row.path.clone(),
                    viewed: !all_viewed,
                })
            }),
        );
        widget::row::with_children(vec![
            folder.into(),
            marked_control(viewed_mark, mark.control(1)),
        ])
        .align_y(Alignment::Center)
        // The end a file's row keeps, so their marks share one column.
        .padding(Padding::ZERO.right(list::INSET))
        .height(Length::Fixed(design::DENSE_ROW_HEIGHT))
        .into()
    }
}

/// The list a shell without a project sidebar shows, one row per open pull
/// request. Choosing a row emits [`Action::Select`].
impl State {
    pub fn set_unavailable_reason(&mut self, reason: Option<String>) {
        self.unavailable_reason = reason;
    }

    /// Why the pane can't list pull requests, and where they can be seen
    /// instead, while it has no source.
    pub fn unavailable(&self) -> (Option<&str>, Option<&Url>) {
        (
            self.unavailable_reason.as_deref(),
            self.unavailable_link.as_ref(),
        )
    }

    /// Offers `link` beside the reason the pane can't list pull requests.
    pub fn set_unavailable_link(&mut self, link: Option<Url>) {
        self.unavailable_link = link;
    }

    /// How far the repository search for the current query has got. Loaded
    /// rows that match locally are shown throughout.
    fn browser_query_status(&self) -> &'static str {
        if self.browser_query.trim().is_empty() {
            ""
        } else if self.current_search().is_some() {
            " · repository searched"
        } else if self.search_request.loading {
            " · searching repository…"
        } else if self.search_request.error.is_some() {
            " · repository search unavailable"
        } else {
            " · searching repository…"
        }
    }

    /// The browser's rows for its query and filter: loaded open pull requests
    /// matching the text, plus the repository search's results for it.
    fn browser_matches(&self) -> Vec<&ListedPullRequest> {
        let query = self.browser_query.trim().to_lowercase();
        let author_query = query.trim_start_matches('@');
        let number_query = query.trim_start_matches('#');
        let open = match &self.list {
            ListState::Ready(rows) => rows.as_slice(),
            _ => &[],
        };
        let requests_confirmed = self.requests.is_confirmed(self.browser_held_at);
        let filtered = |row: &ListedPullRequest| {
            let pr = row.pull_request();
            let state = Holds::at(self.browser_held_at, Some(row.confirmed_at()))
                .shown(WorktreePullRequestState::from_github(pr));
            let open = matches!(
                state,
                Some(WorktreePullRequestState::Open | WorktreePullRequestState::Draft)
            );
            let checks_confirmed = open
                && Holds::at(self.browser_held_at, Some(row.checks_read_at()))
                    .shows(WorktreePullRequestState::Open);
            let request = (open && requests_confirmed)
                .then(|| self.requests.requested().get(&pr.number))
                .flatten();
            self.browser_filter.matches(pr, checks_confirmed, request)
        };
        let search = self.current_search();
        let searched_numbers: BTreeSet<_> = search
            .into_iter()
            .flat_map(|search| &search.rows)
            .map(|row| row.pull_request().number)
            .collect();
        let mut matches: Vec<&ListedPullRequest> = open
            .iter()
            .filter(|row| {
                let pr = row.pull_request();
                query.is_empty()
                    || searched_numbers.contains(&pr.number)
                    || pr.number.to_string() == number_query
                    || match self.browser_keys.get(&pr.number) {
                        Some((title, author)) => {
                            title.contains(&query) || author.contains(author_query)
                        }
                        None => {
                            pr.title.to_lowercase().contains(&query)
                                || pr.author.as_ref().is_some_and(|author| {
                                    author.login.to_lowercase().contains(author_query)
                                })
                        }
                    }
            })
            .collect();
        // Keep partial local matches alongside GitHub's whole-word results.
        // If both lists returned a number, take the newer GitHub lifecycle
        // with its own evidence. Stable sorting keeps the open row on a tie.
        if let Some(search) = search {
            matches.extend(&search.rows);
            matches.sort_by_key(|row| {
                std::cmp::Reverse((row.pull_request().number, row.evidence_order()))
            });
            matches.dedup_by_key(|row| row.pull_request().number);
        }
        matches.retain(|row| filtered(row));
        matches
    }

    /// The current review requests the list hasn't loaded, newest first as it
    /// is.
    fn request_only_rows(&self) -> Vec<&crate::github::review_requests::scan::Requested> {
        if !self.requests.is_confirmed(self.browser_held_at) {
            return Vec::new();
        }
        let query = self.browser_query.trim().to_lowercase();
        let mut rows = Vec::new();
        if matches!(
            self.browser_filter,
            BrowserFilter::NeedsReview | BrowserFilter::ReRequested
        ) {
            let author_query = query.trim_start_matches('@');
            for request in self.requests.requested().values().rev() {
                let entry = &request.entry;
                let listed = self.listed_pull_request(entry.number).is_some();
                if listed
                    || (self.browser_filter == BrowserFilter::ReRequested
                        && request.history
                            != crate::github::review_requests::scan::History::ReRequested)
                    || !(query.is_empty()
                        || entry.title.to_lowercase().contains(&query)
                        || entry.author.as_ref().is_some_and(|author| {
                            author.login.to_lowercase().contains(author_query)
                        })
                        || entry.number.to_string() == query.trim_start_matches('#'))
                {
                    continue;
                }
                rows.push(request);
            }
        }
        rows
    }

    /// The numbers of the list's rows, in the order it shows them.
    fn browser_numbers(&self) -> Vec<u64> {
        (self.browser_matches().iter())
            .map(|row| row.pull_request().number)
            .chain(self.request_only_rows().iter().map(|row| row.entry.number))
            .collect()
    }

    /// The pull request after the one opened last in the list, as it is
    /// filtered now, or the one before it. One that has left the list, as by
    /// merging, still has its place in it, by its number.
    pub fn step(&self, forward: bool) -> Step {
        let numbers = self.browser_numbers();
        let index = match self.last_opened {
            None => Some(0),
            Some(last) => match numbers.iter().position(|number| *number == last) {
                Some(index) if forward => Some(index + 1),
                Some(index) => index.checked_sub(1),
                // The list is newest first.
                None if forward => numbers.iter().position(|number| *number < last),
                None => numbers.iter().rposition(|number| *number > last),
            },
        };
        match index.and_then(|index| numbers.get(index)) {
            Some(&number) => Step::Open(number),
            None if forward && self.lists_more() => Step::More,
            None if numbers.is_empty() => Step::Empty,
            None => Step::End,
        }
    }

    /// What a step says that opened nothing, once [`Self::read_ahead`] has
    /// asked for what it can.
    pub fn stopped(&self, step: Step, forward: bool) -> String {
        if step == Step::End {
            let end = if forward { "last" } else { "first" };
            return format!("That’s the {end} pull request in the list.");
        }
        if self.list_request.loading || self.search_request.loading {
            return "Loading pull requests. Try again in a moment.".into();
        }
        let why = (self.source.as_ref())
            .and_then(|source| browser_paused(self.api.as_ref(), source))
            .or_else(|| match &self.list {
                ListState::Failed(error) => Some(error.clone()),
                _ => self.list_request.error.clone(),
            })
            .or_else(|| self.search_request.error.clone());
        match why {
            Some(why) => format!("Couldn’t list more pull requests. {why}"),
            None if self.lists_more() => {
                "GitHub can’t be read right now. Try again in a moment.".into()
            }
            None => "The list has no other pull request.".into(),
        }
    }

    /// Whether GitHub has more of what the list shows, or is being asked.
    fn lists_more(&self) -> bool {
        if self.browser_query.trim().is_empty() {
            self.list_request.is_appending() || self.list_cursor.is_some()
        } else {
            self.search_request.is_appending()
                || (self.current_search()).is_some_and(|search| search.cursor.is_some())
        }
    }

    /// Keeps the list good to step through while a pull request covers it,
    /// which stops its own reads: loads the next page before its last rows
    /// are reached, and reads it again before what its rows say lapses.
    pub fn read_ahead(&mut self) -> ActionTask {
        const ROWS_LEFT: usize = 5;
        const READ_AGAIN_AFTER: Duration = Duration::from_secs(5 * 60);
        let Some(source) = &self.source else {
            return ActionTask::none();
        };
        let authority = source.repository.authority();
        if self.list_request.loading
            || self.search_request.loading
            || !self.api.polling_ready(&authority, false)
        {
            return ActionTask::none();
        }
        let old = |request: &BrowserRequest| {
            (request.last_refresh).is_none_or(|last| last.elapsed() >= READ_AGAIN_AFTER)
        };
        if old(&self.list_request) {
            let search = if self.search_refresh_eligible() {
                self.load_search(false)
            } else {
                ActionTask::none()
            };
            return ActionTask::batch([self.load_open_list(false), search]);
        }
        let numbers = self.browser_numbers();
        let left = (numbers.iter())
            .position(|number| Some(*number) == self.last_opened)
            .map_or(0, |index| numbers.len() - index - 1);
        if left < ROWS_LEFT && self.lists_more() {
            self.update(Action::LoadMore)
        } else {
            ActionTask::none()
        }
    }

    /// Puts the list, which is drawn afresh once nothing covers it, back
    /// where it was, or as far on as shows the row of what was open last.
    fn return_to_list(&mut self) -> ActionTask {
        let numbers = self.browser_numbers();
        let current = self.browser_viewport.current();
        let offset = numbers
            .iter()
            .position(|number| Some(*number) == self.last_opened)
            .map_or(current, |index| {
                BROWSER_ROWS.reveal(index, self.browser_view(), numbers.len(), current)
            });
        self.browser_viewport.scroll_to(offset);
        iced::widget::operation::scroll_to(
            self.browser_scroll_id.clone(),
            iced::widget::operation::AbsoluteOffset { x: 0.0, y: offset },
        )
    }

    pub fn browser<'a>(&'a self, modal_open: bool) -> Element<'a, Action> {
        self.browser_across(0.0, modal_open)
    }

    /// The [`Self::browser`] of a pane `width` wide.
    pub fn browser_across<'a>(&'a self, width: f32, modal_open: bool) -> Element<'a, Action> {
        let Some(source) = &self.source else {
            let reason = design::caption(self.unavailable_reason.as_deref().unwrap_or(NO_SOURCE))
                .wrapping(iced::widget::text::Wrapping::Word)
                .into();
            let mut children = vec![reason];
            if let Some(link) = &self.unavailable_link {
                children.push(
                    crate::ui_controls::button::secondary("Open on GitHub")
                        .on_press_maybe((!modal_open).then(|| Action::OpenUrl(link.clone())))
                        .into(),
                );
            }
            return widget::container(widget::column::with_children(children).spacing(space::S))
                .padding(Padding::from([space::M, list::icon_x()]))
                .into();
        };
        if self.shows_issues() {
            return self.issue_browser(width, modal_open);
        }
        let host_limited = self
            .api
            .polling_rate_limit(&source.repository.authority())
            .is_some();
        let query = self.browser_query.trim().to_lowercase();
        let search = self.current_search();
        let mut browser_count = 0;
        // How many of the rows are built only in and near view.
        let mut windowed = 0;
        let mut has_matching_rows = false;
        let mut rows: Vec<Element<'a, Action>> = match &self.list {
            ListState::Idle | ListState::Loading if search.is_none() => {
                vec![among_rows(design::caption("Loading pull requests…")).into()]
            }
            ListState::Failed(message) if search.is_none() => vec![
                widget::container(
                    widget::column::with_children(vec![
                        design::caption(format!("Couldn’t list pull requests. {message}"))
                            .wrapping(iced::widget::text::Wrapping::Word)
                            .into(),
                    ])
                    // Paused, it lists them as soon as GitHub allows.
                    .push_maybe((!(self.list_request.paused || host_limited)).then(|| {
                        let retry = if self.list_request.loading {
                            crate::live_read::Retry::Trying
                        } else if modal_open {
                            crate::live_read::Retry::Blocked
                        } else {
                            crate::live_read::Retry::Ready(Action::RetryBrowser)
                        };
                        crate::ui_controls::button::secondary(retry.label())
                            .on_press_maybe(retry.action())
                    }))
                    .spacing(space::S),
                )
                .padding(Padding::from([space::S, list::INSET]))
                .into(),
            ],
            _ => {
                let matches = self.browser_matches();
                browser_count = matches.len();
                has_matching_rows = !matches.is_empty();
                windowed = matches.len();
                let window = BROWSER_ROWS.built(
                    self.browser_viewport.offset(),
                    self.browser_view(),
                    matches.len(),
                );
                let mut rows: Vec<Element<'a, Action>> = vec![
                    widget::Space::new()
                        .height(window.start as f32 * design::PULL_REQUEST_BROWSER_ROW_HEIGHT)
                        .into(),
                ];
                let request_holds = self.requests.holds(self.browser_held_at);
                rows.extend(matches[window.clone()].iter().map(|row| {
                    let pull_request = row.pull_request();
                    let row: Element<'a, Action> = widget::container(browser_row(
                        pull_request,
                        RowHolds {
                            state: Holds::at(self.browser_held_at, Some(row.confirmed_at())),
                            evidence: Holds::at(self.browser_held_at, Some(row.read_at())),
                            checks: Holds::at(self.browser_held_at, Some(row.checks_read_at())),
                            request: request_holds,
                        },
                        self.requests.label(pull_request.number),
                        self.shows(&source.repository, pull_request.number),
                        modal_open,
                    ))
                    .height(design::PULL_REQUEST_BROWSER_ROW_HEIGHT)
                    .align_y(Alignment::Center)
                    .into();
                    row.map(|action| Action::BrowserFenced {
                        generation: self.browser_generation,
                        action: Box::new(action),
                    })
                }));
                rows.push(
                    widget::Space::new()
                        .height(
                            (matches.len() - window.end) as f32
                                * design::PULL_REQUEST_BROWSER_ROW_HEIGHT,
                        )
                        .into(),
                );
                rows
            }
        };
        // Request discovery is independent of the visible list's first page.
        // Offer exact numbers discovered later without inventing missing PR DTOs.
        let request_only_rows = self.request_only_rows();
        browser_count += request_only_rows.len();
        for request in request_only_rows {
            let entry = &request.entry;
            has_matching_rows = true;
            let row: Element<'a, Action> = widget::container(request_row(
                entry,
                self.requests.label(entry.number),
                self.shows(&source.repository, entry.number),
                modal_open,
            ))
            .height(design::PULL_REQUEST_BROWSER_ROW_HEIGHT)
            .align_y(Alignment::Center)
            .into();
            rows.push(row.map(|action| Action::BrowserFenced {
                generation: self.browser_generation,
                action: Box::new(action),
            }));
        }
        if (matches!(self.list, ListState::Ready(_)) || search.is_some()) && !has_matching_rows {
            let message = if !query.is_empty() && search.is_none() {
                if self.search_request.error.is_some() && !self.search_request.loading {
                    "Couldn’t search the repository."
                } else {
                    "Searching the repository…"
                }
            } else if query.is_empty()
                && self.browser_filter == BrowserFilter::All
                && matches!(&self.list, ListState::Ready(prs) if prs.is_empty())
            {
                "No open pull requests."
            } else {
                "No matching open pull requests."
            };
            rows.clear();
            rows.push(
                widget::container(design::caption(message))
                    .padding(Padding::from([space::S, list::INSET]))
                    .into(),
            );
        }
        let count = browser_count;
        // Scrolling is told only when it would build other rows, not on
        // every frame it moves.
        let list: Element<'a, Action> = BROWSER_ROWS.report_scroll(
            crate::interaction::overflow_fade_y(
                widget::scrollable(
                    widget::container(widget::column::with_children(rows))
                        .padding(design::list::scroll_padding(space::XS))
                        .width(Length::Fill),
                )
                .id(self.browser_scroll_id.clone())
                .width(Length::Fill)
                .height(Length::Fill),
                design::base,
            ),
            &self.browser_viewport,
            windowed,
            |offset, height| Action::BrowserViewport { offset, height },
        );
        let find = crate::ui_controls::field::clearable(
            crate::ui_controls::field::search("Search title, #123, @author", &self.browser_query)
                .id(self.search_id())
                .on_input(Action::BrowserQuery),
            &self.browser_query,
            (!modal_open).then(|| Action::BrowserQuery(String::new())),
        );
        let count_caption = if !query.is_empty() {
            Some(format!("{count} matching{}", self.browser_query_status()))
        } else {
            match &self.list {
                ListState::Ready(loaded_rows) => {
                    let loaded = loaded_rows.len();
                    if self.browser_filter == BrowserFilter::All && count == loaded {
                        // All of them are there to see, or to load.
                        None
                    } else {
                        Some(format!("{count} matching · {loaded} loaded"))
                    }
                }
                ListState::Idle | ListState::Loading | ListState::Failed(_) if count > 0 => {
                    Some(format!("{count} matching · 0 loaded"))
                }
                ListState::Idle | ListState::Loading | ListState::Failed(_) => None,
            }
        };
        let filter = crate::ui_controls::field::select(
            &BrowserFilter::ALL,
            Some(self.browser_filter as usize),
            Action::BrowserFilterIndex,
        )
        .name("Filter pull requests");
        let notes = count_caption
            .into_iter()
            .chain(self.requests.status(self.browser_filter).map(Into::into))
            .collect();
        let controls = self.list_controls(width, find, filter.into(), notes, modal_open);
        let mut column = widget::column::with_children(vec![controls]);
        if let Some(number) = number_in(&query) {
            column = column.push(opens_number(
                number,
                (!modal_open).then_some(Action::BrowserFenced {
                    generation: self.browser_generation,
                    action: Box::new(Action::OpenNumber(number)),
                }),
            ));
        }
        let mut column = column.push(list);
        let search_error =
            self.search_request.error.as_ref().filter(|error| {
                !query.is_empty() && self.list_request.error.as_ref() != Some(*error)
            });
        // The rows stay while a later read fails. The lists read again on
        // their own once GitHub allows it; Try again doesn't wait for the
        // cadence, and isn't offered while GitHub's pacing holds the read.
        let list_paused = self.list_request.paused || host_limited;
        let search_paused = self.search_request.paused || host_limited;
        let now_ms = crate::live_read::now_ms();
        let list_error = self.list_request.error.as_ref().map(|error| {
            let text = if !list_paused && matches!(self.list, ListState::Ready(_)) {
                Cow::Owned(crate::live_read::stale_text(
                    "pull requests",
                    self.list_request.read_ms,
                    now_ms,
                    error,
                ))
            } else {
                Cow::Borrowed(error.as_str())
            };
            (text, list_paused)
        });
        let search_error = search_error.map(|error| {
            let text = if !search_paused && search.is_some() {
                Cow::Owned(crate::live_read::stale_text(
                    "search results",
                    self.search_request.read_ms,
                    now_ms,
                    error,
                ))
            } else {
                Cow::Borrowed(error.as_str())
            };
            (text, search_paused)
        });
        let read_errors: Vec<_> = list_error.into_iter().chain(search_error).collect();
        if !read_errors.is_empty() {
            let retrying = self.list_request.loading || self.search_request.loading;
            let retryable = read_errors.iter().any(|(_, paused)| !paused);
            let retry = retryable.then_some(if retrying {
                crate::live_read::Retry::Trying
            } else if modal_open {
                crate::live_read::Retry::Blocked
            } else {
                crate::live_read::Retry::Ready(Action::RetryBrowser)
            });
            column = column.push(Self::browser_error(
                read_errors.into_iter().map(|(error, _)| error),
                retry,
                None,
            ));
        }
        if let Some((number, error)) = &self.open_error {
            let retry = if modal_open {
                crate::live_read::Retry::Blocked
            } else {
                crate::live_read::Retry::Ready(self.open_again(*number))
            };
            let page = self.page_of(*number).map(|url| {
                crate::ui_controls::button::quiet("Open on GitHub")
                    .on_press_maybe((!modal_open).then_some(Action::OpenUrl(url)))
                    .into()
            });
            column = column.push(Self::browser_error(
                [Cow::Owned(format!("Couldn’t open #{number}. {error}"))],
                Some(retry),
                page,
            ));
        }
        let (more, loading) = if query.is_empty() {
            (self.list_cursor.is_some(), self.list_request.loading)
        } else {
            (
                search.is_some_and(|search| search.cursor.is_some()),
                self.search_request.loading,
            )
        };
        if more {
            column = column.push(
                widget::container(
                    crate::ui_controls::button::secondary("Load more pull requests")
                        .on_press_maybe((!modal_open && !loading).then_some(Action::LoadMore)),
                )
                .padding(list::edge_padding(0.0, space::S).left(list::icon_x())),
            );
        }
        column.height(Length::Fill).width(Length::Fill).into()
    }
}

impl State {
    /// Why a browser read failed, with Try again / Trying again… when `retry`
    /// offers one, then `instead`, another way to what it would have read.
    fn browser_error<'a>(
        reasons: impl IntoIterator<Item = Cow<'a, str>>,
        retry: Option<crate::live_read::Retry<Action>>,
        instead: Option<Element<'a, Action>>,
    ) -> Element<'a, Action> {
        let reasons = reasons.into_iter().map(|reason| {
            design::caption(reason)
                .wrapping(iced::widget::text::Wrapping::Word)
                .into()
        });
        widget::container(
            widget::column::with_children(reasons.collect::<Vec<Element<'a, Action>>>())
                .push(
                    widget::row::with_capacity(2)
                        .push_maybe(retry.map(|retry| {
                            crate::ui_controls::button::quiet(retry.label())
                                .on_press_maybe(retry.action())
                        }))
                        .push_maybe(instead)
                        .spacing(space::XS),
                )
                .spacing(space::XS),
        )
        .padding(Padding::from([space::XS, list::icon_x()]))
        .into()
    }
}

/// The number a search is for, as `41` or `#41`.
fn number_in(query: &str) -> Option<u64> {
    let number = query.trim().trim_start_matches('#').parse::<u64>().ok()?;
    (number > 0).then_some(number)
}

/// What opens `number` whether or not a list has it.
fn opens_number<'a>(number: u64, press: Option<Action>) -> Element<'a, Action> {
    widget::container(
        crate::ui_controls::button::secondary(format!("Open #{number}")).on_press_maybe(press),
    )
    .padding([0.0, list::GUTTER])
    .into()
}

/// Why the browser may not ask GitHub now, if the host's budget forbids it.
fn browser_paused(api: &dyn GitHubReviewApi, source: &ReviewSource) -> Option<String> {
    (!api.polling_ready(&source.repository.authority(), true)).then(|| {
        api.polling_rate_limit(&source.repository.authority())
            .map(|limit| limit.to_string())
            .unwrap_or_else(|| {
                "Reading GitHub is paused for a moment and resumes on its own.".into()
            })
    })
}

/// How many pages a request fetches: one more when appending, otherwise
/// enough to keep the depth already loaded.
fn page_limit(append: bool, loaded: usize) -> usize {
    if append {
        1
    } else {
        loaded.div_ceil(50).max(1)
    }
}

/// Fetches up to `page_limit` pages of the open list, or of the repository
/// search for a non-empty `query`, answering as `generation`.
fn fetch_browser_pages(
    api: Arc<dyn GitHubReviewApi>,
    source: ReviewSource,
    query: String,
    cursor: Option<String>,
    page_limit: usize,
    cancellation: CancellationToken,
    generation: u64,
) -> ActionTask {
    ActionTask::perform(
        async move {
            let (reader, result) = tokio::task::spawn_blocking(move || {
                let reader_before = api.reader();
                let mut cursor = cursor;
                let mut rows = Vec::new();
                for _ in 0..page_limit {
                    let page = if query.is_empty() {
                        api.pull_request_page(&source.repository, cursor.as_deref(), &cancellation)
                    } else {
                        api.search_pull_requests(
                            &source.repository,
                            &query,
                            cursor.as_deref(),
                            &cancellation,
                        )
                    }
                    .map_err(|error| error.to_string());
                    let page = match page {
                        Ok(page) => page,
                        Err(error) => return (None, Err(error)),
                    };
                    rows.extend(page.pull_requests);
                    cursor = page.next_cursor;
                    if cursor.is_none() {
                        break;
                    }
                }
                let reader = reader_before.filter(|before| api.reader() == Some(*before));
                (
                    reader,
                    Ok(PullRequestPage {
                        pull_requests: rows,
                        next_cursor: cursor,
                    }),
                )
            })
            .await
            .unwrap_or_else(|error| (None, Err(format!("pull request list task failed: {error}"))));
            Action::ListLoaded {
                generation,
                reader,
                result,
            }
        },
        |action| action,
    )
}

fn browser_unix_ms() -> u64 {
    u64::try_from(jiff::Timestamp::now().as_millisecond()).unwrap_or(0)
}

/// Keep the original positions and timestamps unless a page returned that row.
fn merge_browser_rows(
    rows: &mut Vec<ListedPullRequest>,
    page: Vec<Arc<PullRequest>>,
    read_at: u64,
    reader: Option<u64>,
) {
    let mut positions: HashMap<_, _> = rows
        .iter()
        .enumerate()
        .map(|(index, row)| (row.pull_request().number, index))
        .collect();
    for pull_request in page {
        let number = pull_request.number;
        let listed = ListedPullRequest::from_arc(pull_request, read_at, reader);
        if let Some(&index) = positions.get(&number) {
            if listed.evidence_order() >= rows[index].evidence_order() {
                rows[index] = listed;
            }
        } else {
            positions.insert(number, rows.len());
            rows.push(listed);
        }
    }
}

/// The color of a row's fact, the most pressing first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum FactTone {
    Failed,
    /// It waits for someone.
    Waits,
    Good,
}

impl FactTone {
    fn text(self) -> cosmic::theme::Text {
        cosmic::theme::Text::Custom(match self {
            Self::Failed => design::destructive_text,
            Self::Waits => design::warning_text,
            Self::Good => design::success_text,
        })
    }
}

/// The one fact of a row that takes its color: the most pressing, and the first
/// of several alike.
fn colored_fact(facts: &[(Cow<'_, str>, Option<FactTone>)]) -> Option<usize> {
    facts
        .iter()
        .enumerate()
        .filter_map(|(index, (_, tone))| Some((tone.as_ref()?, index)))
        .min()
        .map(|(_, index)| index)
}

/// Whether GitHub reports merge conflicts on `pull_request` through either its
/// mergeability or merge-state status.
fn pull_request_has_conflicts(pull_request: &PullRequest) -> bool {
    pull_request.merges_cleanly() == Some(false)
        || pull_request
            .merge_state_status
            .as_ref()
            .is_some_and(|status| status.0 == "DIRTY")
}

/// Whether each thing a browser row says still holds, which depends on when it
/// was read.
#[derive(Debug, Clone, Copy, Default)]
struct RowHolds {
    /// Whether it is open, a draft, merged or closed.
    state: Holds,
    /// Its review and conflicts, read with the listing.
    evidence: Holds,
    checks: Holds,
    request: Holds,
}

/// One pull request in the browser: state glyph, title, and number, author,
/// review/conflict status and checks beneath.
fn browser_row<'a>(
    pull_request: &'a PullRequest,
    holds: RowHolds,
    review_request: Option<&'a str>,
    selected: bool,
    modal_open: bool,
) -> Element<'a, Action> {
    let last_state = WorktreePullRequestState::from_github(pull_request);
    let state = holds.state.shown(last_state);
    let open = matches!(
        state,
        Some(WorktreePullRequestState::Open | WorktreePullRequestState::Draft)
    );
    let status = state
        .map(|state| state.label_in_sentence().to_owned())
        .or_else(|| last_state.map(|state| holds.state.lapsed_words_in_sentence(Some(state))));
    let evidence_holds = open && holds.evidence.shows(WorktreePullRequestState::Open);
    let checks = if open && holds.checks.shows(WorktreePullRequestState::Open) {
        CheckStatus::of(pull_request)
    } else {
        CheckStatus::Unknown
    };
    let conflicts = evidence_holds && pull_request_has_conflicts(pull_request);
    let review = if evidence_holds {
        pull_request.work_review()
    } else {
        None
    };
    let glyph = crate::ui_controls::pull_request_state_glyph(state, ROW_ICON_SIZE);
    let glyph = if state.is_none()
        && let Some(status) = &status
    {
        crate::interaction::tooltip(glyph, status.clone())
    } else {
        glyph
    };
    let mut facts: Vec<(Cow<'a, str>, Option<FactTone>)> =
        vec![(Cow::Owned(format!("#{}", pull_request.number)), None)];
    if let Some(author) = &pull_request.author {
        facts.push((Cow::Borrowed(author.login.as_str()), None));
    }
    if state == Some(WorktreePullRequestState::Draft) {
        facts.push((Cow::Borrowed("Draft"), None));
    }
    if conflicts {
        facts.push((Cow::Borrowed("Conflicts"), Some(FactTone::Failed)));
    }
    let requested = if open && holds.request.shows(WorktreePullRequestState::Open) {
        review_request
    } else {
        None
    };
    if let Some(label) = requested {
        facts.push((Cow::Borrowed(label), Some(FactTone::Waits)));
    }
    if let Some(review) = review
        && (requested.is_none() || review != crate::work::Review::Required)
    {
        let tone: Option<FactTone> = match review {
            crate::work::Review::Approved => Some(FactTone::Good),
            crate::work::Review::ChangesRequested => Some(FactTone::Waits),
            crate::work::Review::Required => None,
        };
        facts.push((
            Cow::Borrowed(crate::ui_controls::review_label(review)),
            tone,
        ));
    }
    let checks: Option<(&'static str, Option<FactTone>)> = match checks {
        CheckStatus::Passing => Some(("Checks passing", Some(FactTone::Good))),
        CheckStatus::Pending => Some(("Checks pending", None)),
        CheckStatus::Failing => Some(("Checks failing", Some(FactTone::Failed))),
        CheckStatus::Unknown => None,
    };
    if let Some((label, tone)) = checks {
        facts.push((Cow::Borrowed(label), tone));
    }
    BrowserRow {
        opens: "Review pull request",
        number: pull_request.number,
        title: &pull_request.title,
        glyph,
        status,
        facts,
        selected,
    }
    .view((!modal_open).then_some(Action::Select(pull_request.number)))
}

/// The browser's row for a review request on a pull request the list hasn't
/// loaded, which says what the request's own read does: not its checks.
fn request_row<'a>(
    entry: &'a crate::github::review_requests::Entry,
    review_request: Option<&'a str>,
    selected: bool,
    modal_open: bool,
) -> Element<'a, Action> {
    // Only open pull requests are read for requests.
    let state = if entry.is_draft {
        WorktreePullRequestState::Draft
    } else {
        WorktreePullRequestState::Open
    };
    let mut facts: Vec<(Cow<'a, str>, Option<FactTone>)> =
        vec![(Cow::Owned(format!("#{}", entry.number)), None)];
    if let Some(author) = &entry.author {
        facts.push((Cow::Borrowed(author.login.as_str()), None));
    }
    if entry.is_draft {
        facts.push((Cow::Borrowed("Draft"), None));
    }
    if let Some(label) = review_request {
        facts.push((Cow::Borrowed(label), Some(FactTone::Waits)));
    }
    BrowserRow {
        opens: "Review pull request",
        number: entry.number,
        title: &entry.title,
        glyph: crate::ui_controls::pull_request_state_glyph(Some(state), ROW_ICON_SIZE),
        status: Some(state.label_in_sentence().to_owned()),
        facts,
        selected,
    }
    .view((!modal_open).then_some(Action::OpenNumber(entry.number)))
}

/// What a row of the browser shows, whichever read it came from.
struct BrowserRow<'a> {
    /// What a press does, for its name.
    opens: &'static str,
    number: u64,
    title: &'a str,
    glyph: Element<'a, Action>,
    /// Its state in words, for its name.
    status: Option<String>,
    facts: Vec<(Cow<'a, str>, Option<FactTone>)>,
    selected: bool,
}

impl<'a> BrowserRow<'a> {
    fn view(self, on_press: Option<Action>) -> Element<'a, Action> {
        let Self {
            opens,
            number,
            title,
            glyph,
            status,
            facts,
            selected,
        } = self;
        let mut line = String::new();
        let mut tints = Vec::new();
        let colored = colored_fact(&facts);
        for (index, (label, tone)) in facts.into_iter().enumerate() {
            if label.is_empty() {
                continue;
            }
            if !line.is_empty() {
                line.push_str(" · ");
            }
            let start = line.len();
            line.push_str(&label);
            if let Some(tone) = tone.filter(|_| colored == Some(index)) {
                tints.push((start..line.len(), tone.text()));
            }
        }
        let mut tip = crate::interaction::RichTip::new(title.to_owned());
        if !line.is_empty() {
            tip = tip.note(line.clone());
        }
        let desc = line.clone();
        let mut caption = crate::ui_controls::FadeText::caption(line).width(Length::Fill);
        for (range, class) in tints {
            caption = caption.tint(range, class);
        }
        let content = leading(
            Some(glyph),
            widget::column::with_children(vec![
                crate::ui_controls::fade_text(title)
                    .width(Length::Fill)
                    .into(),
                caption.into(),
            ])
            .width(Length::Fill),
        );
        // Rows are positional: a refresh that inserts or removes a pull request
        // above a held row must not move its press or focus to another number.
        crate::ui_controls::owned(
            number,
            crate::interaction::tooltip_described(
                button::custom(content)
                    .class(sidebar_button_style(selected))
                    .name(match status {
                        Some(status) => format!("{opens} #{number} {title}, {status}"),
                        None => format!("{opens} #{number} {title}"),
                    })
                    .selected(selected)
                    .current(selected)
                    .padding([space::XS, list::INSET])
                    .width(Length::Fill)
                    .on_press_maybe(on_press),
                tip,
                desc,
            ),
        )
    }
}

/// The box that says whether a file, or how much of a folder, was viewed, with
/// what a press does in its tooltip. `None` while that isn't loaded.
fn viewed_control<'a>(
    path: &RepoPath,
    viewed: Option<CheckState>,
    tip: &'static str,
    chord: Option<&str>,
    action: Option<Action>,
) -> Element<'a, Action> {
    let mark = field::checkbox(viewed.unwrap_or(CheckState::Mixed))
        .name(format!("{} viewed", path.display()))
        .on_press_maybe(action);
    // The accent is for what someone marked.
    let mark = if viewed.is_some() { mark } else { mark.quiet() };
    mark.tip(crate::interaction::TipBody::from(tip).shortcut(chord.map(str::to_owned)))
}

/// What a file's row says of a comment on it that isn't sent.
const UNSENT_HERE: &str = "Your comment here isn't sent yet";
/// And of one that isn't as it was when it was marked viewed.
const CHANGED_SINCE: &str = "Changed since you viewed it";

/// `count` of what `one` names, in words.
fn tallied(count: u64, one: &str) -> String {
    format!("{count} {one}{}", if count == 1 { "" } else { "s" })
}

/// How a file's row says that it has an unsent comment or was updated.
#[derive(Clone, Copy)]
enum Marks {
    Words,
    /// Their meaning is in the tooltip.
    Glyphs,
    None,
}

/// `content`, part of a file's row, with what it means above it on hover.
fn row_tip<'a>(
    content: impl Into<Element<'a, Action>>,
    says: impl Into<std::borrow::Cow<'a, str>> + 'a,
) -> Element<'a, Action> {
    widget::tooltip(
        content,
        design::caption(says),
        widget::tooltip::Position::Top,
    )
    .into()
}

/// What [`change_letter`] stands for.
fn change_word(kind: &ChangeKind) -> Option<&'static str> {
    Some(match kind {
        ChangeKind::Added | ChangeKind::Untracked => "added",
        ChangeKind::Modified => "modified",
        ChangeKind::Deleted => "deleted",
        ChangeKind::Renamed => "renamed",
        ChangeKind::Copied => "copied",
        ChangeKind::TypeChanged => "type changed",
        ChangeKind::Unmerged => "unmerged",
        ChangeKind::Ignored | ChangeKind::Unknown(_) => return None,
    })
}

/// A one-letter change status, as review tools conventionally show it.
fn change_letter(kind: &ChangeKind) -> Option<&'static str> {
    Some(match kind {
        ChangeKind::Added | ChangeKind::Untracked => "A",
        ChangeKind::Modified => "M",
        ChangeKind::Deleted => "D",
        ChangeKind::Renamed => "R",
        ChangeKind::Copied => "C",
        ChangeKind::TypeChanged => "T",
        ChangeKind::Unmerged => "U",
        ChangeKind::Ignored | ChangeKind::Unknown(_) => return None,
    })
}

fn change_text_style(kind: &ChangeKind) -> fn(&cosmic::Theme) -> iced::widget::text::Style {
    match kind {
        ChangeKind::Added | ChangeKind::Untracked | ChangeKind::Copied => design::added_text,
        ChangeKind::Deleted => design::removed_text,
        _ => design::muted_text,
    }
}

/// Cached directory tallies and displayed row indices for the pull-request
/// file list across `view()` frames.
#[derive(Default)]
struct FileTreeCache {
    entry: Option<FileTreeCacheEntry>,
    #[cfg(test)]
    builds: usize,
}

impl FileTreeCache {
    fn clear(&mut self) {
        self.entry = None;
    }
}

#[derive(PartialEq, Eq)]
struct FileTreeCacheKey {
    rows_revision: u64,
    rows_ptr: usize,
    rows_len: usize,
    files_ptr: usize,
    files_len: usize,
    file_states: u64,
    hide_viewed: bool,
    file_list_mode: FileListMode,
}

struct FileTreeCacheEntry {
    key: FileTreeCacheKey,
    collapsed: BTreeSet<RepoPath>,
    tallies: Arc<[Tally]>,
    displayed: Arc<[usize]>,
}

fn file_states_digest(files: &[ReviewFile]) -> u64 {
    // FNV-1a over each file's viewed and sync state: O(N) with zero allocations.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for file in files {
        let sync = match file.sync {
            ViewedSync::Unknown => 0u64,
            ViewedSync::Unlisted => 1,
            ViewedSync::Settled => 2,
            ViewedSync::Pending => 3,
            ViewedSync::Unverified => 4,
        };
        let byte = (u64::from(file.viewed) << 3) | sync;
        hash ^= byte;
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

/// How many files are beneath a directory, and how many of them are viewed,
/// have a mark not read yet, or can't be marked.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Tally {
    viewed: usize,
    total: usize,
    unknown: usize,
    unlisted: usize,
}

/// Per row, the files beneath a directory; none for files.
///
/// One pass with a stack of open directories, so a tree of hundreds of files
/// costs hundreds of steps per frame rather than directories times files.
fn directory_tallies(rows: &[Row], files: &[ReviewFile]) -> Vec<Tally> {
    let mut tallies = vec![Tally::default(); rows.len()];
    let mut open: Vec<(usize, usize)> = Vec::new();
    for (index, row) in rows.iter().enumerate() {
        while open.last().is_some_and(|(_, depth)| *depth >= row.depth) {
            open.pop();
        }
        match row.file {
            Some(file) => {
                let file = &files[file];
                for (directory, _) in &open {
                    let tally = &mut tallies[*directory];
                    tally.viewed += usize::from(file.viewed);
                    tally.total += 1;
                    tally.unknown += usize::from(file.sync == ViewedSync::Unknown);
                    tally.unlisted += usize::from(file.sync == ViewedSync::Unlisted);
                }
            }
            None => open.push((index, row.depth)),
        }
    }
    tallies
}

/// Keep the original indices so directory marks still use tallies over all
/// files, including those hidden under a folded folder.
fn visible_review_rows<'a>(
    rows: &'a [Row],
    collapsed: &BTreeSet<RepoPath>,
) -> impl Iterator<Item = (usize, &'a Row)> {
    let mut skip_below = None;
    rows.iter().enumerate().filter(move |(_, row)| {
        if let Some(depth) = skip_below {
            if row.depth > depth {
                return false;
            }
            skip_below = None;
        }
        if row.file.is_none() && is_folded(collapsed, &row.path, &row.innermost) {
            skip_below = Some(row.depth);
        }
        true
    })
}

/// The tree in display order, with each file row pointing at its file.
fn tree_rows(files: &[ReviewFile]) -> Vec<Row> {
    let paths: Vec<RepoPath> = files.iter().map(|file| file.entry.path.clone()).collect();
    let index: HashMap<&RepoPath, usize> = paths
        .iter()
        .enumerate()
        .map(|(index, path)| (path, index))
        .collect();
    build_change_tree(&paths)
        .into_iter()
        .map(|entry| Row {
            label: entry.label.into_boxed_str(),
            file: if entry.directory {
                None
            } else {
                index.get(&entry.path).copied()
            },
            depth: entry.depth,
            path: entry.path,
            innermost: entry.innermost,
        })
        .collect()
}

/// Git's entries carry the rename pairs and measured counts; GitHub's carry
/// the viewed marks. Git leads, GitHub-only paths follow so nothing GitHub
/// lists goes unmarkable.
fn join_files(entries: &[DiffEntry], files: &PullRequestFiles) -> Vec<ReviewFile> {
    let mut remote: HashMap<&str, &crate::github::PullRequestFile> = files
        .files
        .iter()
        .map(|file| (file.path.as_str(), file))
        .collect();
    let mut joined: Vec<ReviewFile> = entries
        .iter()
        .map(|entry| {
            let viewed = remote
                .remove(entry.path.display().as_ref())
                .is_some_and(|file| file.viewer_viewed_state == FileViewedState::Viewed);
            ReviewFile {
                entry: entry.clone(),
                viewed,
                sync: ViewedSync::Settled,
            }
        })
        .collect();
    let mut extra: Vec<&crate::github::PullRequestFile> = remote.into_values().collect();
    extra.sort_by(|a, b| a.path.cmp(&b.path));
    for file in extra {
        let Ok(path) = RepoPath::parse(&file.path) else {
            continue;
        };
        joined.push(ReviewFile {
            entry: DiffEntry {
                path,
                old_path: None,
                kind: github_change_kind(file.change_type.as_ref().map(|value| value.0.as_str())),
                added_lines: Some(file.additions),
                removed_lines: Some(file.deletions),
            },
            viewed: file.viewer_viewed_state == FileViewedState::Viewed,
            sync: ViewedSync::Settled,
        });
    }
    joined
}

fn github_change_kind(change_type: Option<&str>) -> ChangeKind {
    match change_type.map(str::to_ascii_uppercase).as_deref() {
        Some("ADDED") => ChangeKind::Added,
        Some("MODIFIED") => ChangeKind::Modified,
        Some("DELETED") => ChangeKind::Deleted,
        Some("RENAMED") => ChangeKind::Renamed,
        Some("COPIED") => ChangeKind::Copied,
        Some("CHANGED") => ChangeKind::TypeChanged,
        _ => ChangeKind::Unknown('?'),
    }
}

fn viewed_outcome(
    outcome: Result<ReviewMutationOutcome<()>, crate::github::GitHubError>,
) -> ViewedOutcome {
    match outcome {
        Ok(ReviewMutationOutcome::Applied(())) => ViewedOutcome::Applied,
        Ok(ReviewMutationOutcome::NotApplied { failure }) => {
            ViewedOutcome::NotApplied(failure.message)
        }
        Ok(ReviewMutationOutcome::OutcomeUnknown { failure }) => {
            ViewedOutcome::Unknown(failure.message)
        }
        // Validation and process failures never reached GitHub, and a rate limit
        // is its refusal; anything else may have been applied.
        Err(
            error @ (crate::github::GitHubError::Validation(_)
            | crate::github::GitHubError::RateLimited { .. }
            | crate::github::GitHubError::Process(_)),
        ) => ViewedOutcome::NotApplied(error.to_string()),
        Err(error) => ViewedOutcome::Unknown(error.to_string()),
    }
}

/// Drops the fetched ranges of pull requests not in `retain`, so closed ones
/// stop pinning their objects. Best effort: a failure costs disk, not
/// correctness, and the next listing retries it. A shell that lists pull
/// requests itself calls this when its listing lands; a state with a source
/// does so on its own.
pub fn prune_fetched_refs(
    git: ReviewGit,
    worktree: PathBuf,
    retain: Vec<u64>,
    cancellation: CancellationToken,
) -> iced::Task<()> {
    iced::Task::future(async move {
        drop(
            tokio::task::spawn_blocking(move || {
                git.prune_pull_request_refs(&worktree, &retain, &cancellation)
            })
            .await,
        );
    })
}

fn metadata_matches_context(pull_request: &PullRequest, context: &ReviewContext) -> bool {
    pull_request.head_ref_oid == context.head_oid
        && pull_request
            .id
            .as_ref()
            .is_none_or(|id| id == &context.pull_request_id)
        && pull_request
            .base_ref_oid
            .as_ref()
            .is_none_or(|oid| oid == &context.base_oid)
}

fn same_diff_authority(a: &ReviewContext, b: &ReviewContext) -> bool {
    a.pull_request_id == b.pull_request_id
        && a.head_oid == b.head_oid
        && a.base_oid == b.base_oid
        && a.viewer == b.viewer
}

/// What a pull request that GitHub has no answer for says, which is the same
/// whether it is gone or kept from this account.
const PULL_REQUEST_MISSING: &str = "This pull request no longer exists, or you can't see it.";

/// Why GitHub couldn't be asked about a pull request, as the person reads it.
fn read_failure(error: impl std::fmt::Display) -> String {
    let error = error.to_string();
    if error.contains("Could not resolve to a PullRequest") {
        PULL_REQUEST_MISSING.to_owned()
    } else {
        error
    }
}

/// The remote of the checkout that `target`'s repository is read from.
fn review_remote(
    git: &dyn crate::repository::PullRequestGit,
    target: &ReviewTarget,
    cancellation: &CancellationToken,
) -> Result<String, String> {
    git.matching_remote(&target.worktree, &target.repository, cancellation)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| {
            format!(
                "No Git remote in this worktree points at {}/{}.",
                target.repository.owner, target.repository.name
            )
        })
}

/// The commits `target` was listed with, which are the ones it has now unless
/// something was pushed since. GitHub says which while they are fetched.
fn listed_range(
    git: &dyn crate::repository::PullRequestGit,
    target: &ReviewTarget,
    remote: &str,
    cancellation: &CancellationToken,
) -> Option<(PullRequestFetch, Result<PullRequestRange, RepositoryError>)> {
    let listed = &target.pull_request;
    let fetch = PullRequestFetch {
        remote: remote.to_owned(),
        number: listed.number,
        base_branch: ValidatedBranchName::parse(listed.base_ref_name.as_str()).ok()?,
        base: Some(Oid::parse(listed.base_ref_oid.as_deref()?).ok()?),
        head: Oid::parse(&listed.head_ref_oid).ok()?,
    };
    let range = git.fetch_pull_request_range(&target.worktree, &fetch, cancellation);
    Some((fetch, range))
}

/// What a scoped thread returned, or its panic here.
fn joined<T>(thread: std::thread::ScopedJoinHandle<'_, T>) -> T {
    thread
        .join()
        .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
}

/// The whole load, on the blocking pool: GitHub's view of the pull request,
/// the fetch that brings its objects here, then the file list from the
/// fetched range. A head that moves meanwhile is re-read once.
fn load_review(
    api: &dyn GitHubReviewApi,
    git: &dyn crate::repository::PullRequestGit,
    target: &ReviewTarget,
    previous: Option<&Loaded>,
    cancellation: &CancellationToken,
) -> Result<Loaded, String> {
    let key = PullRequestKey::new(target.repository.clone(), target.pull_request.number)
        .map_err(|error| error.to_string())?;
    let reader_before = api.reader();
    // The context query fences the expensive Git lane. Unchanged revisions
    // need only fresh viewed/conversation data, never another fetch or diff.
    // A review that opens needs all of it, so nothing waits for that query
    // which can be asked beside it.
    let (initial, mut header, remote, mut early) = if previous.is_some() {
        (api.review_refresh(&key, cancellation), None, None, None)
    } else {
        // Report GitHub's refusal without waiting for the header or
        // speculative fetch, even when they are running on a device.
        let (beside, _tie) = cancellation.child();
        let beside = &beside;
        std::thread::scope(|scope| {
            let header = scope.spawn(|| api.pull_request(&key, beside));
            let git = scope.spawn(|| {
                let remote = review_remote(git, target, beside);
                let range = remote
                    .as_ref()
                    .ok()
                    .and_then(|remote| listed_range(git, target, remote, beside));
                (remote, range)
            });
            let initial = api.review_refresh(&key, cancellation);
            if initial.is_err() {
                beside.cancel();
            }
            let header = joined(header);
            let (remote, range) = joined(git);
            (initial, Some(header), Some(remote), range)
        })
    };
    let initial = initial.map_err(read_failure)?;
    let initial_context = &initial.context;
    if let Some(previous) = previous
        && same_diff_authority(&previous.context, initial_context)
    {
        let page = initial.files;
        if !file_pages::matches_context(&page, initial_context) {
            return Err("The signed-in account or pull request changed while refreshing viewed marks. It’s read again shortly.".into());
        }
        let mut pull_request = previous.pull_request.clone();
        let discussion_stamp = initial
            .metadata
            .as_ref()
            .map(|metadata| metadata.updated_at.clone());
        let reader = if let Some(metadata) = initial.metadata {
            pull_request.title = metadata.title;
            pull_request.body = metadata.body;
            pull_request.state = metadata.state;
            pull_request.is_draft = metadata.is_draft;
            pull_request.base_ref_name = metadata.base_ref_name;
            pull_request.head_ref_name = metadata.head_ref_name;
            pull_request.updated_at = metadata.updated_at;
            pull_request.review_decision = metadata.review_decision;
            reader_before.filter(|before| api.reader() == Some(*before))
        } else {
            None
        };
        return Ok(Loaded {
            context: initial.context,
            pull_request,
            discussion_stamp,
            files: PullRequestFiles {
                files: page.files,
                truncated: false,
            },
            next_file_cursor: page.next_cursor,
            merging: initial.merging,
            reader,
            ..previous.clone()
        });
    }
    let mut initial = Some(initial);
    let remote = remote.unwrap_or_else(|| review_remote(git, target, cancellation))?;
    let mut attempts = 0;
    let (pull_request, context, page, range, discussion_stamp, merging) = loop {
        let snapshot = match initial.take() {
            Some(snapshot) => snapshot,
            None => api
                .review_refresh(&key, cancellation)
                .map_err(read_failure)?,
        };
        let context = snapshot.context;
        let files = snapshot.files;
        let merging = snapshot.merging;
        let discussion_stamp = snapshot.metadata.map(|metadata| metadata.updated_at);
        let pull_request = header
            .take()
            .unwrap_or_else(|| api.pull_request(&key, cancellation))
            .map_err(read_failure)?;
        if !metadata_matches_context(&pull_request, &context) {
            if attempts == 0 {
                attempts += 1;
                continue;
            }
            return Err(
                "The pull request changed while loading its header. It’s read again shortly."
                    .into(),
            );
        }
        let base_branch = ValidatedBranchName::parse(pull_request.base_ref_name.as_str())
            .map_err(|error| error.to_string())?;
        if !file_pages::matches_context(&files, &context) {
            if attempts == 0 {
                attempts += 1;
                continue;
            }
            return Err("The signed-in account or pull request changed while loading viewed marks. It’s read again shortly.".into());
        }
        let commit = |oid: &str| Oid::parse(oid).map_err(|error| error.to_string());
        let fetch = PullRequestFetch {
            remote: remote.clone(),
            number: target.pull_request.number,
            base_branch,
            base: Some(commit(&context.base_oid)?),
            head: commit(&context.head_oid)?,
        };
        let range = early
            .take()
            .filter(|(listed, range)| {
                *listed == fetch
                    && !matches!(range, Err(RepositoryError::PullRequestHeadMoved { .. }))
            })
            .map_or_else(
                || git.fetch_pull_request_range(&target.worktree, &fetch, cancellation),
                |(_, range)| range,
            );
        match range {
            Ok(range) => {
                break (
                    pull_request,
                    context,
                    files,
                    range,
                    discussion_stamp,
                    merging,
                );
            }
            Err(RepositoryError::PullRequestHeadMoved { .. }) if attempts == 0 => {
                attempts += 1;
            }
            Err(error) => return Err(error.to_string()),
        }
    };
    let reader = reader_before.filter(|before| api.reader() == Some(*before));
    let entries = git
        .range_diff_entries(
            &target.worktree,
            &range.merge_base,
            &range.head,
            cancellation,
        )
        .map_err(|error| error.to_string())?;
    Ok(Loaded {
        pull_request,
        context,
        files: PullRequestFiles {
            files: page.files,
            truncated: false,
        },
        next_file_cursor: page.next_cursor,
        range,
        entries,
        discussion_stamp,
        merging,
        reader,
    })
}

/// Shared by shells that hand out one API to many panes.
pub type SharedApi = Arc<dyn GitHubReviewApi>;

/// A review API that records mutations and answers from a script, for tests
/// of the state machine above and of the shells that drive it.
#[cfg(any(test, feature = "test-support"))]
pub struct ScriptedApi {
    pub viewed: std::sync::Mutex<Vec<(String, bool)>>,
    pub viewed_outcome: std::sync::Mutex<ReviewMutationOutcome<()>>,
    pub conversation: std::sync::Mutex<crate::github::PullRequestConversation>,
    conversation_error: std::sync::Mutex<Option<crate::github::GitHubError>>,
    /// What each read of the activity answers, the last one from then on.
    pub(crate) activities: std::sync::Mutex<
        std::collections::VecDeque<Result<crate::github::PullRequestActivity, String>>,
    >,
    pub(crate) activity_calls: std::sync::atomic::AtomicUsize,
    pub submitted: std::sync::Mutex<Vec<crate::github::SubmitReviewRequest>>,
    pub context: std::sync::Mutex<Option<ReviewContext>>,
    pub context_calls: std::sync::atomic::AtomicUsize,
    pub page: std::sync::Mutex<Option<crate::github::PullRequestFilePage>>,
    pub batch_calls: std::sync::atomic::AtomicUsize,
    pub replies: std::sync::Mutex<Vec<crate::github::ReplyToThreadRequest>>,
    /// Each comment on a pull request itself, with the pull request's ID.
    pub comments: std::sync::Mutex<Vec<(String, String)>>,
    pub comment_outcome: std::sync::Mutex<ReviewMutationOutcome<()>>,
    /// Each edited review comment's ID, with its new text.
    pub updates: std::sync::Mutex<Vec<(String, String)>>,
    pub discarded: std::sync::Mutex<Vec<String>>,
    pub merge_base: std::sync::Mutex<Option<String>>,
    pub merge_base_calls: std::sync::atomic::AtomicUsize,
    pub search_pages: std::sync::Mutex<std::collections::VecDeque<PullRequestPage>>,
    pub searches: std::sync::Mutex<Vec<(String, Option<String>)>>,
    /// Pages of issues, in the order they are answered with.
    pub issue_pages: std::sync::Mutex<std::collections::VecDeque<crate::github::IssuePage>>,
    /// Whether open ones were asked for, the search and the cursor.
    pub issue_reads: std::sync::Mutex<Vec<(bool, String, Option<String>)>>,
    /// Every issue there is; any other number is a pull request's.
    pub issues: std::sync::Mutex<Vec<crate::github::IssueDetail>>,
}

#[cfg(any(test, feature = "test-support"))]
impl ScriptedApi {
    pub(crate) fn new() -> Self {
        Self {
            viewed: std::sync::Mutex::new(Vec::new()),
            viewed_outcome: std::sync::Mutex::new(ReviewMutationOutcome::Applied(())),
            conversation: std::sync::Mutex::new(Default::default()),
            conversation_error: Default::default(),
            activities: Default::default(),
            activity_calls: Default::default(),
            submitted: std::sync::Mutex::new(Vec::new()),
            context: Default::default(),
            context_calls: Default::default(),
            page: Default::default(),
            batch_calls: Default::default(),
            replies: Default::default(),
            comments: Default::default(),
            comment_outcome: std::sync::Mutex::new(ReviewMutationOutcome::Applied(())),
            updates: Default::default(),
            discarded: Default::default(),
            merge_base: Default::default(),
            merge_base_calls: Default::default(),
            search_pages: Default::default(),
            searches: Default::default(),
            issue_pages: Default::default(),
            issue_reads: Default::default(),
            issues: Default::default(),
        }
    }
}

#[cfg(any(test, feature = "test-support"))]
impl GitHubReviewApi for ScriptedApi {
    fn issue_page(
        &self,
        _repository: &GitHubRepoKey,
        open: bool,
        search: &str,
        cursor: Option<&str>,
        _cancellation: &CancellationToken,
    ) -> Result<crate::github::IssuePage, crate::github::GitHubError> {
        self.issue_reads
            .lock()
            .unwrap()
            .push((open, search.to_owned(), cursor.map(str::to_owned)));
        Ok(self
            .issue_pages
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(crate::github::IssuePage {
                issues: Vec::new(),
                next_cursor: None,
            }))
    }

    fn issue(
        &self,
        _repository: &GitHubRepoKey,
        number: u64,
        _cancellation: &CancellationToken,
    ) -> Result<Option<crate::github::IssueDetail>, crate::github::GitHubError> {
        let issues = self.issues.lock().unwrap();
        Ok(issues
            .iter()
            .find(|issue| issue.issue.number == number)
            .cloned())
    }

    fn set_issue_state(
        &self,
        _repository: &GitHubRepoKey,
        id: &str,
        state: crate::work::IssueState,
        _cancellation: &CancellationToken,
    ) -> Result<ReviewMutationOutcome<()>, crate::github::GitHubError> {
        for issue in self.issues.lock().unwrap().iter_mut() {
            if issue.id == id {
                issue.issue.state = state;
            }
        }
        Ok(ReviewMutationOutcome::Applied(()))
    }

    fn search_pull_requests(
        &self,
        _repository: &GitHubRepoKey,
        query: &str,
        cursor: Option<&str>,
        _: &CancellationToken,
    ) -> Result<PullRequestPage, crate::github::GitHubError> {
        self.searches
            .lock()
            .unwrap()
            .push((query.to_owned(), cursor.map(str::to_owned)));
        Ok(self
            .search_pages
            .lock()
            .unwrap()
            .pop_front()
            .expect("scripted search page"))
    }

    fn pull_request(
        &self,
        _key: &PullRequestKey,
        _cancellation: &CancellationToken,
    ) -> Result<PullRequest, crate::github::GitHubError> {
        unreachable!("tests install targets directly")
    }
    fn pull_request_page(
        &self,
        _repository: &GitHubRepoKey,
        _cursor: Option<&str>,
        _cancellation: &CancellationToken,
    ) -> Result<PullRequestPage, crate::github::GitHubError> {
        unreachable!("tests install pages directly")
    }
    fn review_context(
        &self,
        _key: &PullRequestKey,
        _cancellation: &CancellationToken,
    ) -> Result<ReviewContext, crate::github::GitHubError> {
        self.context_calls
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok(self
            .context
            .lock()
            .unwrap()
            .clone()
            .expect("scripted context"))
    }

    fn review_merge_base(
        &self,
        _: &PullRequestKey,
        _: &str,
        _: &str,
        _: &CancellationToken,
    ) -> Result<String, crate::github::GitHubError> {
        self.merge_base_calls
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok(self
            .merge_base
            .lock()
            .unwrap()
            .clone()
            .expect("scripted merge base"))
    }

    fn pull_request_file_page(
        &self,
        _key: &PullRequestKey,
        _cursor: Option<&str>,
        _cancellation: &CancellationToken,
    ) -> Result<crate::github::PullRequestFilePage, crate::github::GitHubError> {
        Ok(self
            .page
            .lock()
            .unwrap()
            .clone()
            .expect("scripted file page"))
    }

    fn pull_request_files(
        &self,
        _key: &PullRequestKey,
        _cancellation: &CancellationToken,
    ) -> Result<PullRequestFiles, crate::github::GitHubError> {
        unreachable!("tests install loads directly")
    }

    fn conversation(
        &self,
        _key: &PullRequestKey,
        _cancellation: &CancellationToken,
    ) -> Result<crate::github::PullRequestConversation, crate::github::GitHubError> {
        if let Some(error) = self.conversation_error.lock().unwrap().take() {
            return Err(error);
        }
        Ok(self.conversation.lock().unwrap().clone())
    }

    fn activity(
        &self,
        _key: &PullRequestKey,
        _cancellation: &CancellationToken,
    ) -> Result<crate::github::PullRequestActivity, crate::github::GitHubError> {
        self.activity_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let mut activities = self.activities.lock().unwrap();
        let next = if activities.len() > 1 {
            activities.pop_front()
        } else {
            activities.front().cloned()
        };
        next.unwrap_or_else(|| Err("Nothing was scripted".into()))
            .map_err(crate::github::GitHubError::Inspection)
    }

    fn start_review(
        &self,
        _repository: &GitHubRepoKey,
        _pull_request_id: &str,
        _commit_oid: &str,
        _cancellation: &CancellationToken,
    ) -> Result<ReviewMutationOutcome<crate::github::PendingReview>, crate::github::GitHubError>
    {
        unreachable!()
    }

    fn add_review_thread(
        &self,
        _repository: &GitHubRepoKey,
        _request: &crate::github::AddReviewThreadRequest,
        _cancellation: &CancellationToken,
    ) -> Result<
        ReviewMutationOutcome<crate::github::PullRequestReviewThread>,
        crate::github::GitHubError,
    > {
        unreachable!()
    }

    fn add_comment(
        &self,
        _repository: &GitHubRepoKey,
        pull_request_id: &str,
        body: &str,
        _cancellation: &CancellationToken,
    ) -> Result<ReviewMutationOutcome<()>, crate::github::GitHubError> {
        self.comments
            .lock()
            .unwrap()
            .push((pull_request_id.to_owned(), body.to_owned()));
        Ok(self.comment_outcome.lock().unwrap().clone())
    }

    fn reply_to_thread(
        &self,
        _repository: &GitHubRepoKey,
        request: &crate::github::ReplyToThreadRequest,
        _cancellation: &CancellationToken,
    ) -> Result<ReviewMutationOutcome<crate::github::PullRequestComment>, crate::github::GitHubError>
    {
        self.replies.lock().unwrap().push(request.clone());
        Ok(ReviewMutationOutcome::Applied(serde_json::from_value(serde_json::json!({
            "id":"reply", "body":request.body, "createdAt":"2026-01-01T00:00:00Z", "url":"https://github.com/o/r/pull/1#reply"
        })).unwrap()))
    }

    fn update_comment(
        &self,
        _repository: &GitHubRepoKey,
        comment_id: &str,
        body: &str,
        _cancellation: &CancellationToken,
    ) -> Result<ReviewMutationOutcome<crate::github::PullRequestComment>, crate::github::GitHubError>
    {
        self.updates
            .lock()
            .unwrap()
            .push((comment_id.to_owned(), body.to_owned()));
        Ok(ReviewMutationOutcome::Applied(serde_json::from_value(serde_json::json!({
            "id":comment_id, "body":body, "createdAt":"2026-01-01T00:00:00Z", "url":"https://github.com/o/r/pull/1#comment"
        })).unwrap()))
    }

    fn delete_comment(
        &self,
        _repository: &GitHubRepoKey,
        _comment_id: &str,
        _cancellation: &CancellationToken,
    ) -> Result<ReviewMutationOutcome<()>, crate::github::GitHubError> {
        unreachable!()
    }

    fn submit_review(
        &self,
        _repository: &GitHubRepoKey,
        request: &crate::github::SubmitReviewRequest,
        _cancellation: &CancellationToken,
    ) -> Result<ReviewMutationOutcome<crate::github::SubmittedReview>, crate::github::GitHubError>
    {
        self.submitted.lock().unwrap().push(request.clone());
        Ok(ReviewMutationOutcome::Applied(
            crate::github::SubmittedReview {
                id: "submitted".into(),
                state: crate::github::RemoteValue("APPROVED".into()),
                url: Url::parse("https://github.com/o/r/pull/1#review-1").unwrap(),
            },
        ))
    }

    fn discard_review(
        &self,
        _repository: &GitHubRepoKey,
        review_id: &str,
        _cancellation: &CancellationToken,
    ) -> Result<ReviewMutationOutcome<()>, crate::github::GitHubError> {
        self.discarded.lock().unwrap().push(review_id.into());
        Ok(ReviewMutationOutcome::Applied(()))
    }

    fn set_thread_resolved(
        &self,
        _repository: &GitHubRepoKey,
        _thread_id: &str,
        _resolved: bool,
        _cancellation: &CancellationToken,
    ) -> Result<ReviewMutationOutcome<()>, crate::github::GitHubError> {
        unreachable!()
    }

    fn set_file_viewed(
        &self,
        _repository: &GitHubRepoKey,
        _pull_request_id: &str,
        path: &str,
        viewed: bool,
        _cancellation: &CancellationToken,
    ) -> Result<ReviewMutationOutcome<()>, crate::github::GitHubError> {
        self.viewed.lock().unwrap().push((path.to_owned(), viewed));
        Ok(match &*self.viewed_outcome.lock().unwrap() {
            ReviewMutationOutcome::Applied(()) => ReviewMutationOutcome::Applied(()),
            ReviewMutationOutcome::NotApplied { failure } => ReviewMutationOutcome::NotApplied {
                failure: failure.clone(),
            },
            ReviewMutationOutcome::OutcomeUnknown { failure } => {
                ReviewMutationOutcome::OutcomeUnknown {
                    failure: failure.clone(),
                }
            }
        })
    }

    fn set_files_viewed(
        &self,
        repository: &GitHubRepoKey,
        pr: &str,
        paths: &[String],
        viewed: bool,
        cancellation: &CancellationToken,
    ) -> Vec<(
        String,
        Result<ReviewMutationOutcome<()>, crate::github::GitHubError>,
    )> {
        self.batch_calls
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        paths
            .iter()
            .map(|path| {
                (
                    path.clone(),
                    self.set_file_viewed(repository, pr, path, viewed, cancellation),
                )
            })
            .collect()
    }

    fn list_pull_requests(
        &self,
        _request: &crate::github::ListPullRequestsRequest,
        _cancellation: &CancellationToken,
    ) -> Result<Vec<PullRequest>, crate::github::GitHubError> {
        unreachable!("tests install lists directly")
    }
}

/// Fixtures the application's tests share with this module's.
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod test_support {
    use super::*;
    use crate::github::{PullRequestFile, RemoteValue};
    use crate::repository::ValidatedRefName;

    pub fn path(value: &str) -> RepoPath {
        RepoPath::parse(value).unwrap()
    }

    pub fn entry(value: &str, kind: ChangeKind) -> DiffEntry {
        DiffEntry {
            path: path(value),
            old_path: None,
            kind,
            added_lines: Some(1),
            removed_lines: None,
        }
    }

    pub fn remote_file(value: &str, viewed: bool) -> PullRequestFile {
        PullRequestFile {
            path: value.to_owned(),
            additions: 1,
            deletions: 0,
            change_type: Some(RemoteValue("MODIFIED".into())),
            viewer_viewed_state: if viewed {
                FileViewedState::Viewed
            } else {
                FileViewedState::Unviewed
            },
        }
    }

    pub fn pull_request(number: u64) -> PullRequest {
        crate::github::fixture_pull_request(number)
    }

    /// What the review's notice says.
    pub fn notice_text(state: &State) -> Option<&str> {
        state.notice.as_deref()
    }

    /// Lists these pull requests, as if GitHub had just answered.
    pub fn list(state: &mut State, numbers: &[u64]) {
        let rows = numbers
            .iter()
            .map(|number| Arc::new(pull_request(*number)))
            .map(|request| ListedPullRequest::from_arc(request, browser_unix_ms(), None));
        state.list = ListState::Ready(rows.collect());
    }

    pub fn target(number: u64) -> ReviewTarget {
        ReviewTarget {
            repository: GitHubRepoKey::new("github.com", None, "o", "r").unwrap(),
            worktree: PathBuf::from("/repo"),
            pull_request: Arc::new(pull_request(number)),
        }
    }

    pub fn loaded(entries: Vec<DiffEntry>, files: Vec<PullRequestFile>) -> Loaded {
        let head = Oid::parse("a".repeat(40)).unwrap();
        Loaded {
            discussion_stamp: None,
            merging: None,
            reader: None,
            pull_request: pull_request(1),
            context: ReviewContext {
                pull_request_id: "PR_1".into(),
                head_oid: head.as_str().to_owned(),
                base_oid: "b".repeat(40),
                viewer: "me".into(),
                viewer_is_author: false,
                pending: None,
            },
            next_file_cursor: None,
            files: PullRequestFiles {
                files,
                truncated: false,
            },
            range: PullRequestRange {
                number: 1,
                base_branch: ValidatedBranchName::parse("main").unwrap(),
                head_mirror: ValidatedRefName::parse("refs/cagents/pull/1/head").unwrap(),
                base_mirror: ValidatedRefName::parse("refs/cagents/pull/1/base").unwrap(),
                head,
                base_tip: Oid::parse("b".repeat(40)).unwrap(),
                merge_base: Oid::parse("c".repeat(40)).unwrap(),
            },
            entries,
        }
    }

    pub fn state() -> (State, Arc<ScriptedApi>) {
        let api = Arc::new(ScriptedApi::new());
        let state = State::new(api.clone(), RepositoryService::system("git"));
        (state, api)
    }

    /// GitHub's answers for viewed marks, as the task that sent them brings
    /// them.
    pub fn viewed_answer(state: &State, results: Vec<(RepoPath, bool, ViewedOutcome)>) -> Action {
        state.viewed.settle(&results);
        Action::ViewedApplied {
            sending: state.viewed.id(),
            number: state
                .target
                .as_ref()
                .map_or(1, |target| target.pull_request.number),
            results,
        }
    }

    /// Answers the load the state is waiting on, as the worker would.
    pub fn finish_load(state: &mut State, loaded: Loaded) {
        drop(state.update(Action::Loaded {
            generation: state.generation,
            load: state.load_generation,
            result: Ok(Arc::new(loaded)),
        }));
    }

    pub fn browser_reply(
        state: &mut State,
        read_at: u64,
        result: Result<PullRequestPage, String>,
    ) -> Action {
        state.list_request.started_at = read_at;
        Action::ListLoaded {
            generation: state.list_request.generation,
            reader: None,
            result,
        }
    }

    pub fn browser_reply_as(
        state: &mut State,
        read: Option<crate::work::Read>,
        result: Result<PullRequestPage, String>,
    ) -> Action {
        let read_at = read.map_or(0, |read| read.at_unix_ms);
        state.list_request.started_at = read_at;
        Action::ListLoaded {
            generation: state.list_request.generation,
            reader: read.map(|read| read.reader),
            result,
        }
    }

    /// Shows `target` as a loaded review, idle and last read a full interval
    /// ago, so it is due its next read.
    pub fn ready_due_review(state: &mut State, target: ReviewTarget) {
        state.target = Some(target);
        state.load = LoadState::Ready;
        state.refreshing = false;
        state.load_started = None;
        state.force_conversation = false;
        state.last_refresh = Some(Instant::now() - REVIEW_REFRESH_INTERVAL);
    }

    pub fn ready_due_browser(state: &mut State) {
        drop(state.update(Action::ListLoaded {
            generation: state.list_request.generation,
            reader: None,
            result: Ok(PullRequestPage {
                pull_requests: Vec::new(),
                next_cursor: None,
            }),
        }));
        state.list_request.last_refresh = Some(Instant::now() - Duration::from_secs(31));
    }
}

#[cfg(test)]
pub(crate) mod tests;

/// The pull request list's rows, which it builds only in and near view. Its
/// container holds the padding and the scrollbar's rail.
const BROWSER_ROWS: crate::interaction::UniformRows = crate::interaction::UniformRows {
    height: design::PULL_REQUEST_BROWSER_ROW_HEIGHT,
    gap: 0.0,
    padding: 0.0,
    rail_in_padding: true,
};

/// How tall the pull request list's view is taken to be before it first
/// says.
const BROWSER_VIEW: f32 = 480.0;

impl State {
    /// How tall the pull request list's view is, as it last said.
    fn browser_view(&self) -> f32 {
        match self.browser_viewport.view() {
            view if view > 0.0 => view,
            _ => BROWSER_VIEW,
        }
    }
}

#[cfg(test)]
mod browser_window_tests;

#[cfg(test)]
mod repository_integration_tests;

impl Action {
    /// Constructs a fenced line-comment start action from the fence and anchor
    /// accepted by `RepositoryRuntime`.
    pub fn begin_line_comment(
        fence: crate::repository_widget::ReviewLineFence,
        anchor: discussion::Anchor,
    ) -> Self {
        Self::Discussion(discussion_ui::Action::Fenced {
            generation: fence.generation,
            authority_revision: fence.authority_revision,
            action: Box::new(discussion_ui::Action::Begin(anchor)),
        })
    }
}

impl crate::repository_widget::DiffReviewHost for State {
    type Action = Action;

    fn waits_to_open(&self) -> bool {
        State::waits_to_open(self)
    }

    fn shown_part(
        &self,
        path: &Path,
        basis: &DiffBasis,
    ) -> Option<crate::repository_widget::DiffShownPart> {
        State::shown_part(self, path, basis)
    }

    fn show_whole_action(&self, path: RepoPath, whole: bool) -> Self::Action {
        Action::ShowWhole { path, whole }
    }

    fn select_file_action(&self, path: RepoPath) -> Self::Action {
        Action::SelectFile(path)
    }

    fn has_discussion_authority(&self) -> bool {
        State::has_discussion_authority(self)
    }

    fn read_only_comment_refusal(&self) -> &'static str {
        discussion_ui::READ_ONLY_UNTIL_ANSWERED
    }

    fn is_current(&self, basis: &DiffBasis) -> bool {
        State::is_current(self, basis)
    }

    fn has_annotation(
        &self,
        path: &str,
        old: Option<u32>,
        new: Option<u32>,
        leading: bool,
    ) -> bool {
        State::has_annotation(self, path, old, new, leading)
    }

    fn has_leading_annotation(&self, path: &str, line_counts: [usize; 2]) -> bool {
        State::has_leading_annotation(self, path, line_counts)
    }

    fn leading_annotation<'a>(
        &'a self,
        path: &'a str,
        line_counts: [usize; 2],
    ) -> Element<'a, Self::Action> {
        State::leading_annotation(self, path, line_counts)
    }

    fn annotation<'a>(
        &'a self,
        path: &'a str,
        old: Option<u32>,
        new: Option<u32>,
        leading: bool,
    ) -> Element<'a, Self::Action> {
        State::annotation(self, path, old, new, leading)
    }

    fn line_comment_fence(&self) -> crate::repository_widget::ReviewLineFence {
        crate::repository_widget::ReviewLineFence {
            generation: self.generation,
            authority_revision: self.authority_revision,
        }
    }

    fn discussions_within(
        &self,
        path: &str,
        old: std::ops::RangeInclusive<u32>,
        new: std::ops::RangeInclusive<u32>,
    ) -> usize {
        State::discussions_within(self, path, old, new)
    }

    fn annotation_revision(&self) -> (u64, u64) {
        State::annotation_revision(self)
    }
}
