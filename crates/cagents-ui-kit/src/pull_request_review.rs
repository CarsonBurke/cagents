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
    collections::{BTreeMap, BTreeSet, HashMap},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use cosmic::{
    Element,
    iced::{self, Alignment, Length, Padding},
    widget::{self, button},
};
use url::Url;

use crate::{
    design::{self, ROW_ICON_SIZE, space},
    github::{
        FileViewedState, GitHubRepoKey, GitHubReviewApi, PullRequest, PullRequestFiles,
        PullRequestKey, PullRequestPage, ReviewContext, ReviewMutationOutcome,
    },
    question::Question,
    repository::{
        CancellationToken, ChangeKind, DiffBasis, DiffEntry, Oid, PullRequestRange, RepoPath,
        RepositoryError, RepositoryService, ValidatedBranchName, build_file_tree,
        line_change_counts,
    },
    sidebar::{CheckStatus, FileListMode, WorktreePullRequestState, sidebar_button_style},
    ui_controls::{Holds, Icon, icon_button},
};

type ActionTask = iced::Task<Action>;

/// The Git a review reads and fetches with: this computer's, or a device
/// window's device's, as [`cagents_source_control::window_review`] picks.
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
    submit: widget::Id,
    /// Review / Finish review, which opens the review popover.
    review: widget::Id,
    /// The existing-checkout offer's answers, asked beneath the summary
    /// while the review popover may ask its own, and Check out pull
    /// request, which asks it.
    offer_dismiss: widget::Id,
    offer_confirm: widget::Id,
    checkout: widget::Id,
}

impl Default for QuestionIds {
    fn default() -> Self {
        Self {
            dismiss: widget::Id::unique(),
            confirm: widget::Id::unique(),
            discard_in_review: widget::Id::unique(),
            discard_in_composer: widget::Id::unique(),
            submit: widget::Id::unique(),
            review: widget::Id::unique(),
            offer_dismiss: widget::Id::unique(),
            offer_confirm: widget::Id::unique(),
            checkout: widget::Id::unique(),
        }
    }
}

pub use cagents::review_cache as cache;
pub mod checkout;
pub mod checkout_ui;
pub mod discussion;
pub mod discussion_ui;
pub mod file_pages;
pub mod request_ui;

/// Indent per tree level, matching the sidebar's file tree.
const TREE_INDENT: u16 = 12;

/// The slot an icon sits in, matching the sidebar's rows.
const ROW_ICON_WIDTH: f32 = 20.0;

/// How often an open review, and the browser's lists, are read while on
/// screen in the focused window, through the host's shared GitHub pacing.
const REVIEW_REFRESH_INTERVAL: Duration = Duration::from_secs(30);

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

/// A checkout always starts from the exact commit shown by the review. The
/// private fetch ref can move when another window refreshes the same PR.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckoutTarget {
    pub repository: PathBuf,
    pub number: u64,
    pub head: crate::repository::Oid,
    pub pull_request: Option<PullRequestKey>,
    pub head_ref_name: String,
    pub head_repository: Option<GitHubRepoKey>,
}

impl CheckoutTarget {
    /// A caller without a forge identity can still request a local commit checkout.
    pub fn read_only(repository: PathBuf, number: u64, head: crate::repository::Oid) -> Self {
        Self {
            repository,
            number,
            head,
            pull_request: None,
            head_ref_name: String::new(),
            head_repository: None,
        }
    }

    pub fn suggested_branch(&self) -> String {
        if self.head_ref_name.is_empty() {
            format!("pr/{}", self.number)
        } else {
            self.head_ref_name.clone()
        }
    }
}

/// Whether a file's local viewed mark matches GitHub's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewedSync {
    /// This file's remote viewed state has not been fetched.
    Unknown,
    /// GitHub agrees with the mark shown.
    Settled,
    /// A mutation is in flight; the mark shown is the optimistic one.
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
    SetSource(Option<ReviewSource>),
    Cached {
        generation: u64,
        result: Result<Option<Arc<cache::Snapshot>>, String>,
    },
    CacheSaved {
        generation: u64,
        order: u64,
        draft_version: Option<String>,
        result: Result<(), String>,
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
    Refresh,
    RefreshIfDue(Instant),
    /// Back to the list, forgetting the target.
    Close,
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
    /// Marks the selected file viewed and moves to the next one.
    ToggleViewedAndAdvance,
    ViewedApplied {
        generation: u64,
        authority_revision: u64,
        results: Vec<(RepoPath, bool, ViewedOutcome)>,
    },
    ViewedBatchSummary {
        generation: u64,
        authority_revision: u64,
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
                        | discussion_ui::Action::Reanchored { .. }
                )
        )
    }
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
    Checkout(CheckoutTarget),
    OpenCheckout(PathBuf),
    /// Which pull request is under review changed; `None` after `Close`.
    SelectionChanged(Option<u64>),
    /// A discussion of the whole file opened above the first diff row, so
    /// the diff scrolls back to it.
    RevealFileDiscussion,
}

/// One row of the rendered tree: a directory or a file.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Row {
    path: RepoPath,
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

/// One browser result and the successful request that supplied it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListedPullRequest {
    pull_request: Arc<PullRequest>,
    read_at: u64,
    updated_at: Option<jiff::Timestamp>,
}

impl ListedPullRequest {
    fn new(pull_request: PullRequest, read_at: u64) -> Self {
        Self {
            updated_at: pull_request.updated_at.parse().ok(),
            pull_request: Arc::new(pull_request),
            read_at,
        }
    }

    fn evidence_order(&self) -> (Option<jiff::Timestamp>, u64) {
        (self.updated_at, self.read_at)
    }

    fn lapses_at(&self) -> Option<u64> {
        let state = WorktreePullRequestState::from_github(&self.pull_request)?;
        let at = state.holds_until(Some(self.read_at));
        (at != u64::MAX).then_some(at)
    }
}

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
    /// The start time of the request that may confirm its returned rows.
    started_at: u64,
    /// What the in-flight request searches for; empty for the open list.
    query: String,
}

impl BrowserRequest {
    /// Starts a request as `generation`, abandoning any still in flight.
    fn start(&mut self, generation: u64, append: bool, query: String) -> CancellationToken {
        self.cancellation.cancel();
        self.cancellation = CancellationToken::new();
        self.generation = generation;
        self.loading = true;
        self.appending = append;
        self.error = None;
        self.paused = false;
        self.last_refresh = Some(Instant::now());
        self.started_at = browser_unix_ms();
        self.query = query;
        self.cancellation.clone()
    }

    /// Abandons the request in flight; its answer will be ignored.
    fn cancel(&mut self) {
        self.cancellation.cancel();
        self.loading = false;
    }

    /// Whether `generation` answers the request in flight.
    fn answers(&self, generation: u64) -> bool {
        self.loading && self.generation == generation
    }

    fn due(&self, now: Instant) -> bool {
        !self.loading
            && self
                .last_refresh
                .is_none_or(|last| now.saturating_duration_since(last) >= REVIEW_REFRESH_INTERVAL)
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
        request: Option<&crate::github::review_requests::scan::Requested>,
    ) -> bool {
        match self {
            Self::All => true,
            Self::Drafts => pull_request.is_draft,
            Self::Ready => !pull_request.is_draft,
            Self::Passing => {
                CheckStatus::from_checks(&pull_request.check_summaries()) == CheckStatus::Passing
            }
            Self::Failing => {
                CheckStatus::from_checks(&pull_request.check_summaries()) == CheckStatus::Failing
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
    /// The device a device window's review runs on. Checking a pull request
    /// out works this computer's worktrees, so the pane says where to do it
    /// instead of offering it.
    checkout_device: Option<String>,
    parked_discussions: Vec<(ReviewTarget, discussion_ui::DiscussionState)>,
    api: Arc<dyn GitHubReviewApi>,
    cache: Option<Arc<dyn cache::Store>>,
    cache_dirty: bool,
    cache_order: u64,
    cache_owner: String,
    cache_save_error: bool,
    cache_loading: bool,
    cached_viewer: Option<String>,
    restore_selection: Option<RepoPath>,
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
    /// The pull request opening by number couldn't be read, and why.
    open_error: Option<(u64, String)>,
    browser_query: String,
    browser_keys: BTreeMap<u64, (String, String)>,
    /// Where the list of pull requests is scrolled, and how tall its view.
    browser_viewport: crate::interaction::ListScroll,
    browser_filter: BrowserFilter,
    browser_held_at: u64,
    browser_lapse: Option<(u64, iced::task::Handle)>,
    requests: request_ui::State,
    target: Option<ReviewTarget>,
    /// Bumped on every `Open` and `Close`: results from another target are
    /// dropped whatever they carried.
    generation: u64,
    /// Bumped per load within a target, so a refresh supersedes the load
    /// before it without invalidating viewed mutations in flight.
    load_generation: u64,
    last_refresh: Option<Instant>,
    cancellation: CancellationToken,
    viewed_cancellation: CancellationToken,
    // A mutation can settle before an older refresh returns. Keep those
    // acknowledged marks until a read started after their outcome can verify them.
    viewed_after_load: BTreeSet<RepoPath>,
    load: LoadState,
    /// True while a refresh runs behind an already listed set of files.
    refreshing: bool,
    context: Option<ReviewContext>,
    loaded_snapshot: Option<Arc<Loaded>>,
    force_conversation: bool,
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
    file_list_mode: FileListMode,
    hide_viewed: bool,
    collapsed_directories: BTreeSet<RepoPath>,
    selected: Option<RepoPath>,
    notice: Option<String>,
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
        self.cancellation.cancel();
        self.viewed_cancellation.cancel();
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
        self.restore_drafts(snapshot.drafts.clone(), snapshot.drafts_version.clone());
        self.restore_selection = snapshot.selected.clone();
        // A browser row may already know a newer head. Keep only the path
        // preference in that case; cached marks belong to the old head.
        if target.pull_request.head_ref_oid != snapshot.range.head.as_str() {
            return;
        }
        self.cached_viewer = Some(snapshot.viewer.clone());
        self.notice = Some(format!(
            "Cached review for {} · read only until GitHub answers",
            snapshot.viewer
        ));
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
        if let Some(path) = self.restore_selection.take() {
            self.select_file(path);
        }
    }

    fn persist_cache(&mut self) -> ActionTask {
        if !std::mem::take(&mut self.cache_dirty) {
            return ActionTask::none();
        }
        let (Some(cache), Some(target), Some(range)) =
            (self.cache.clone(), &self.target, &self.range)
        else {
            return ActionTask::none();
        };
        let Ok(key) = PullRequestKey::new(target.repository.clone(), target.pull_request.number)
        else {
            return ActionTask::none();
        };
        let mut pull_request = (*target.pull_request).clone();
        pull_request.head_ref_oid = range.head.as_str().to_owned();
        pull_request.base_ref_oid = Some(range.base_tip.as_str().to_owned());
        let viewer = if let Some(context) = &self.context {
            pull_request.id = Some(context.pull_request_id.clone());
            context.viewer.clone()
        } else if let Some(viewer) = &self.cached_viewer {
            viewer.clone()
        } else {
            return ActionTask::none();
        };
        let write_order = cache::WriteOrder::capture();
        let draft_version = self
            .drafts_need_save()
            .then(|| uuid::Uuid::new_v4().to_string());
        let snapshot = cache::Snapshot {
            key,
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
                .filter(|file| file.sync == ViewedSync::Unknown)
                .map(|file| file.entry.path.clone())
                .collect(),
            selected: self.selected.clone(),
            drafts: self.local_drafts(),
            drafts_changed: self.drafts_need_save(),
            drafts_owner: Some(self.cache_owner.clone()),
            drafts_version: draft_version.clone(),
            drafts_basis: self.draft_cache_basis(),
            saved_ms: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis()
                .try_into()
                .unwrap_or(u64::MAX),
        };
        static ORDER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let order = ORDER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.cache_order = order;
        let generation = self.generation;
        ActionTask::perform(
            async move {
                let result = tokio::task::spawn_blocking(move || {
                    write_order.and_then(|write_order| cache.save(&snapshot, &write_order))
                })
                .await
                .unwrap_or_else(|error| Err(error.to_string()));
                Action::CacheSaved {
                    generation,
                    order,
                    draft_version,
                    result,
                }
            },
            |action| action,
        )
    }

    pub fn new(
        api: Arc<dyn GitHubReviewApi>,
        git: impl crate::repository::PullRequestGit + 'static,
    ) -> Self {
        Self::with_git(api, Arc::new(git))
    }

    /// [`Self::new`] with Git chosen at run time, such as a device's.
    pub fn with_git(api: Arc<dyn GitHubReviewApi>, git: ReviewGit) -> Self {
        Self {
            unavailable_reason: None,
            unavailable_link: None,
            discussion: discussion_ui::DiscussionState::default(),
            existing_checkout: checkout_ui::Confirmation::default(),
            checkout_device: None,
            parked_discussions: Vec::new(),
            api,
            cache: None,
            cache_dirty: false,
            cache_order: 0,
            cache_owner: uuid::Uuid::new_v4().to_string(),
            cache_save_error: false,
            cache_loading: false,
            cached_viewer: None,
            restore_selection: None,
            git,
            source: None,
            list: ListState::Idle,
            browser_generation: 0,
            list_cursor: None,
            list_request: BrowserRequest::default(),
            search: None,
            search_request: BrowserRequest::default(),
            open_error: None,
            browser_query: String::new(),
            browser_keys: BTreeMap::new(),
            browser_viewport: crate::interaction::ListScroll::default(),
            browser_filter: BrowserFilter::default(),
            browser_held_at: 0,
            browser_lapse: None,
            requests: request_ui::State::default(),
            target: None,
            generation: 0,
            load_generation: 0,
            last_refresh: None,
            cancellation: CancellationToken::new(),
            viewed_cancellation: CancellationToken::new(),
            viewed_after_load: BTreeSet::new(),
            load: LoadState::Idle,
            refreshing: false,
            context: None,
            loaded_snapshot: None,
            force_conversation: true,
            authority_revision: 0,
            range: None,
            files: Vec::new(),
            files_truncated: false,
            pages: file_pages::Pages::default(),
            file_scroll_id: widget::Id::unique(),
            question_ids: QuestionIds::default(),
            reveal_row: None,
            rows: Vec::new(),
            file_list_mode: FileListMode::Tree,
            hide_viewed: false,
            collapsed_directories: BTreeSet::new(),
            selected: None,
            notice: None,
            read_error: None,
            notice_survives_load: None,
            effects: Vec::new(),
            syntax_theme: crate::settings::SyntaxTheme::default(),
        }
    }

    /// Points the state's own list at a repository. A change of source drops
    /// the list and any review of the old one.
    pub fn set_source(&mut self, source: Option<ReviewSource>) -> ActionTask {
        if self.source == source {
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
        let closed = self.close();
        match self.source {
            Some(_) => ActionTask::batch([closed, self.load_list()]),
            None => closed,
        }
    }

    pub fn source(&self) -> Option<&ReviewSource> {
        self.source.as_ref()
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn browser_is_refreshing(&self) -> bool {
        self.list_request.loading
    }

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
        self.notice = Some(format!("Could not prepare PR checkout. {error}"));
    }

    /// Reviews on `device`, which can't yet check a pull request out into a
    /// worktree: Check out pull request is then unavailable, and says how
    /// to check it out on the device instead.
    pub fn set_checkout_device(&mut self, device: Option<String>) {
        self.checkout_device = device;
    }

    /// How to check out the pull request on the review's device, when the
    /// pane can't, as Check out pull request's tooltip says it.
    pub fn checkout_guidance(&self) -> Option<String> {
        self.guidance_for(self.target.as_ref()?.pull_request.number)
    }

    fn guidance_for(&self, number: u64) -> Option<String> {
        let device = self.checkout_device.as_deref()?;
        Some(format!(
            "Checking out isn't available in a device window yet. \
             Run \"gh pr checkout {number}\" in a terminal on {device}."
        ))
    }

    /// Shows how to check out pull request `number` on the device as the
    /// pane's notice, for a checkout asked for other than by its button.
    /// Whether one was shown.
    pub fn report_checkout_guidance(&mut self, number: u64) -> bool {
        let guidance = self.guidance_for(number);
        let shown = guidance.is_some();
        if shown {
            self.notice = guidance;
        }
        shown
    }

    /// The pane's notice, as text.
    pub fn notice_text(&self) -> Option<&str> {
        self.notice.as_deref()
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

    pub fn is_open(&self) -> bool {
        self.target.is_some()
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
            .filter(|row| row.pull_request.number == number)
            .max_by_key(|row| row.evidence_order())
            .map(|row| &row.pull_request)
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
    /// Pull-request checkout requested by the review, if any (last wins).
    pub checkout: Option<CheckoutTarget>,
    /// Existing checkout directory the user asked to open, if any (last wins).
    pub open_checkout: Option<PathBuf>,
    /// Updated selected PR number for shells that persist selection (last wins).
    pub selection_changed: Option<Option<u64>>,
}

impl State {
    /// Drains all accumulated [`Effect`]s, applies the repository-runtime
    /// effects (`OpenFile`, `NextChange`, `PreviousChange`, `CloseFile`,
    /// `RevealFileDiscussion`) directly to `runtime`, and returns the
    /// remaining shell-level actions (URLs, checkout, selection persistence).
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
            checkout: None,
            open_checkout: None,
            selection_changed: None,
        };
        for effect in self.take_effects() {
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
                Effect::OpenUrl(url) => applied.open_urls.push(url),
                Effect::Checkout(target) => applied.checkout = Some(target),
                Effect::OpenCheckout(path) => applied.open_checkout = Some(path),
                Effect::SelectionChanged(number) => applied.selection_changed = Some(number),
            }
        }
        applied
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
        let task = self.update_inner(action);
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
        ActionTask::batch([
            task,
            reveal,
            self.load_file_page(false),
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
                match result {
                    Ok(Some(snapshot)) => self.adopt_cache(Arc::unwrap_or_clone(snapshot)),
                    Ok(None) => {}
                    Err(error) => {
                        self.notice = Some(format!("Could not read review cache: {error}"))
                    }
                }
                self.refreshing = self.load == LoadState::Ready;
                self.start_load()
            }
            Action::CacheSaved {
                generation,
                order,
                draft_version,
                result,
            } => {
                if generation == self.generation && order == self.cache_order {
                    match result {
                        Ok(()) => {
                            self.cache_save_error = false;
                            self.drafts_cache_saved(draft_version);
                        }
                        Err(error) => {
                            self.cache_save_error = true;
                            self.notice = Some(format!("Could not save review draft: {error}"))
                        }
                    }
                }
                ActionTask::none()
            }
            Action::RetryCacheSave => {
                self.cache_dirty = true;
                self.cache_save_error = false;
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
            Action::SetSource(source) => self.set_source(source),
            Action::BrowserFocused => {
                if self.target.is_none()
                    && self.source.as_ref().is_some_and(|source| {
                        self.api
                            .polling_ready(&source.repository.authority(), false)
                    })
                {
                    // Only what the cadence would read by now, so leaving the
                    // window briefly costs no reads.
                    let now = Instant::now();
                    let open = if self.list_request.due(now) {
                        self.load_open_list(false)
                    } else {
                        ActionTask::none()
                    };
                    let search = if self.search_request.due(now) {
                        self.load_search(false)
                    } else {
                        ActionTask::none()
                    };
                    ActionTask::batch([open, search])
                } else if self.review_refresh_due(Instant::now()) {
                    // Back to an open review that went stale while the window
                    // was elsewhere: read it now rather than at the next tick.
                    self.refresh_mode(false)
                } else {
                    ActionTask::none()
                }
            }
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
                self.browser_viewport.reset();
                // A search for older text is obsolete, and so is its error.
                // The open list it filters locally is unaffected.
                self.search_request.cancel();
                self.search_request.error = None;
                ActionTask::batch([
                    iced::widget::operation::scroll_to(
                        widget::Id::new("pr.browser"),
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
                    self.browser_filter = *filter;
                    self.browser_viewport.reset();
                }
                iced::widget::operation::scroll_to(
                    widget::Id::new("pr.browser"),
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
            Action::ListLoaded { generation, result } => {
                let succeeded = result.is_ok();
                let loaded = if self.list_request.answers(generation) {
                    self.list_request.loading = false;
                    self.open_list_loaded(result)
                } else if self.search_request.answers(generation) {
                    self.search_request.loading = false;
                    self.search_loaded(result);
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
                let list = if self.list_request.error.is_some()
                    || matches!(self.list, ListState::Failed(_))
                {
                    self.load_open_list(false)
                } else {
                    ActionTask::none()
                };
                let search = if self.search_request.error.is_some() {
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
                    Ok(target) => self.open(target),
                    Err(message) => {
                        self.open_error = Some((number, message));
                        ActionTask::none()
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
                match result {
                    Ok(loaded) => {
                        let unchanged_conversation = !self.force_conversation
                            && loaded.context.pending.is_none()
                            && self.discussion.has_conversation()
                            && self.loaded_snapshot.as_ref().is_some_and(|previous| {
                                loaded.discussion_stamp.is_some()
                                    && loaded.discussion_stamp == previous.discussion_stamp
                                    && same_diff_authority(&loaded.context, &previous.context)
                            });
                        self.force_conversation = false;
                        self.loaded_snapshot = Some(loaded.clone());
                        self.adopt(&loaded);
                        if unchanged_conversation {
                            return ActionTask::none();
                        }
                        return self.load_discussion();
                    }
                    Err(message) => {
                        self.pages.hidden_reread = false;
                        if self.load == LoadState::Loading {
                            self.load = LoadState::Failed(message);
                        } else {
                            self.read_error = Some(message);
                        }
                    }
                }
                ActionTask::none()
            }
            Action::Refresh => self.refresh(),
            Action::RefreshIfDue(now) => {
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
                    let search = if self.search_request.due(now) {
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
            Action::Close => self.close(),
            Action::SelectFile(path) => {
                self.select_file(path);
                ActionTask::none()
            }
            Action::ToggleDirectory(path) => {
                if !self.collapsed_directories.remove(&path) {
                    self.collapsed_directories.insert(path);
                }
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
            Action::ToggleViewedAndAdvance => {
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
                    self.pages.hydrate_all = true;
                    return ActionTask::none();
                }
                let viewed = !self.files[index].viewed;
                let task = self.set_viewed(vec![index], viewed);
                if viewed {
                    self.step_file(1);
                }
                task
            }
            Action::ViewedApplied {
                generation,
                authority_revision,
                results,
            } => {
                if generation != self.generation || authority_revision != self.authority_revision {
                    return ActionTask::none();
                }
                let mut shortfall = ViewedShortfall::default();
                for (_, _, outcome) in &results {
                    shortfall.record(outcome);
                }
                let total = results.len();
                for (path, viewed, outcome) in results {
                    let Some(index) = self.file_index(&path) else {
                        continue;
                    };
                    if self.refreshing || self.load == LoadState::Loading {
                        self.viewed_after_load.insert(path.clone());
                    }
                    self.pages.revalidate.remove(&path);
                    let file = &mut self.files[index];
                    match outcome {
                        ViewedOutcome::Applied => {
                            file.sync = ViewedSync::Settled;
                        }
                        // The message may be a local refusal sent before
                        // GitHub was asked, so the notice names no actor.
                        ViewedOutcome::NotApplied(message) => {
                            file.viewed = !viewed;
                            file.sync = ViewedSync::Settled;
                            self.notice = Some(format!(
                                "Could not mark {} as {}. {message}",
                                path.display(),
                                if viewed { "viewed" } else { "not viewed" }
                            ));
                        }
                        ViewedOutcome::Unknown(message) => {
                            file.sync = ViewedSync::Unverified;
                            self.notice = Some(format!(
                                "The viewed mark on {} could not be confirmed yet and is checked again shortly. {message}",
                                path.display()
                            ));
                        }
                    }
                }
                if total > 1 && !shortfall.is_empty() {
                    self.notice = Some(shortfall.summary(total));
                }
                self.cache_dirty = true;
                ActionTask::none()
            }
            Action::ViewedBatchSummary {
                generation,
                authority_revision,
                shortfall,
                total,
            } => {
                if generation == self.generation
                    && authority_revision == self.authority_revision
                    && !shortfall.is_empty()
                {
                    // One summary for the whole operation, replacing the
                    // notices of its batches.
                    self.notice = Some(shortfall.summary(total));
                }
                ActionTask::none()
            }
            Action::OpenUrl(url) => {
                self.effects.push(Effect::OpenUrl(url));
                ActionTask::none()
            }
            Action::Checkout => {
                if let Some(number) = self.target.as_ref().map(|t| t.pull_request.number)
                    && self.report_checkout_guidance(number)
                {
                    return ActionTask::none();
                }
                if !self.refreshing
                    && !self.existing_checkout.busy()
                    && let (Some(target), Some(context), Some(range)) =
                        (&self.target, &self.context, &self.range)
                    && context.head_oid == range.head.as_str()
                {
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
                ActionTask::none()
            }
            Action::ExistingCheckout(action) => self.update_existing_checkout(action),
            Action::DismissNotice => {
                self.notice = None;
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
        if self.block_discussion_navigation() {
            return ActionTask::none();
        }
        let closed = self.close();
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
                        .map_err(|error| error.to_string())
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

    fn open_list_loaded(&mut self, result: Result<PullRequestPage, String>) -> ActionTask {
        let page = match result {
            Ok(page) => page,
            Err(message) => {
                self.list_request.paused = false;
                if matches!(self.list, ListState::Ready(_)) {
                    self.list_request.error = Some(message);
                } else {
                    self.list = ListState::Failed(message);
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
        merge_browser_rows(&mut rows, page.pull_requests, self.list_request.started_at);
        self.browser_keys = rows
            .iter()
            .map(|row| &row.pull_request)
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
        self.list_request.error = None;
        // A partial page cannot establish which PR refs are obsolete.
        if self.list_cursor.is_none() {
            self.prune_fetched_refs()
        } else {
            ActionTask::none()
        }
    }

    fn search_loaded(&mut self, result: Result<PullRequestPage, String>) {
        let query = std::mem::take(&mut self.search_request.query);
        let page = match result {
            Ok(page) => page,
            Err(message) => {
                self.search_request.error = Some(message);
                self.search_request.paused = false;
                return;
            }
        };
        let mut rows = match self.search.take() {
            Some(search) if self.search_request.appending && search.query == query => search.rows,
            _ => Vec::new(),
        };
        merge_browser_rows(
            &mut rows,
            page.pull_requests,
            self.search_request.started_at,
        );
        self.search = Some(RepositorySearch {
            query,
            rows,
            cursor: page.next_cursor,
        });
        self.search_request.error = None;
    }

    /// One wake for both lists, even when the window stops polling GitHub.
    fn hold_browser_pull_requests(&mut self, now: u64) -> ActionTask {
        self.browser_held_at = now;
        let open = match &self.list {
            ListState::Ready(rows) => rows.as_slice(),
            _ => &[],
        };
        let searched = self.search.as_ref().map_or(&[][..], |search| &search.rows);
        let next = open
            .iter()
            .chain(searched)
            .filter_map(ListedPullRequest::lapses_at)
            .filter(|&at| at > now)
            .min();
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
            .map(|row| row.pull_request.number)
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

    fn open(&mut self, target: ReviewTarget) -> ActionTask {
        if self.target.as_ref() == Some(&target) {
            return ActionTask::none();
        }
        if self.block_discussion_navigation() {
            return ActionTask::none();
        }
        let number = target.pull_request.number;
        self.reset_target();
        self.open_error = None;
        if let Some(index) = self.parked_discussions.iter().position(|(saved, _)| {
            saved.repository == target.repository
                && saved.worktree == target.worktree
                && saved.pull_request.number == number
        }) {
            self.discussion = self.parked_discussions.swap_remove(index).1;
            self.discussion.restyle(self.syntax_theme);
        }
        self.target = Some(target);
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

    fn close(&mut self) -> ActionTask {
        if self.block_discussion_navigation() {
            return ActionTask::none();
        }
        let was_open = self.target.is_some();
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
        self.cache_save_error = false;
        self.cached_viewer = None;
        self.restore_selection = None;
        let discussion = std::mem::take(&mut self.discussion);
        if discussion.has_local_work()
            && let Some(target) = self.target.clone()
        {
            self.parked_discussions
                .push((target, discussion.into_draft_state()));
        }
        self.cancellation.cancel();
        self.cancellation = CancellationToken::new();
        self.viewed_cancellation.cancel();
        self.viewed_cancellation = CancellationToken::new();
        self.generation = self.generation.wrapping_add(1);
        self.load_generation = 0;
        self.notice_survives_load = None;
        self.viewed_after_load.clear();
        self.last_refresh = None;
        self.target = None;
        self.load = LoadState::Idle;
        self.refreshing = false;
        self.context = None;
        self.loaded_snapshot = None;
        self.force_conversation = true;
        self.range = None;
        self.files.clear();
        self.pages = file_pages::Pages::default();
        self.file_scroll_id = widget::Id::unique();
        self.reveal_row = None;
        self.files_truncated = false;
        self.rows.clear();
        self.collapsed_directories.clear();
        // The shell's viewer is showing a file of the review that is going
        // away; left alone it would keep rendering a range nothing owns.
        if self.selected.take().is_some() {
            self.effects.push(Effect::CloseFile);
        }
        self.notice = None;
        self.read_error = None;
    }

    fn refresh(&mut self) -> ActionTask {
        self.refresh_mode(true)
    }

    /// Whether the open review is due its automatic read at `now`: idle,
    /// allowed by the host's shared GitHub pacing, and last read at least
    /// [`REVIEW_REFRESH_INTERVAL`] ago. The cadence and a return to the
    /// review both ask, so neither reads it more often than the other would.
    fn review_refresh_due(&self, now: Instant) -> bool {
        // The previous read's reread of hidden marks goes first.
        let rereading_hidden =
            self.pages.error.is_none() && self.hidden_revalidation_origin().is_some();
        !(self.refreshing || rereading_hidden || self.discussion_is_busy())
            && self.target.as_ref().is_some_and(|target| {
                self.api
                    .polling_ready(&target.repository.authority(), false)
            })
            && self
                .last_refresh
                .is_some_and(|last| now.saturating_duration_since(last) >= REVIEW_REFRESH_INTERVAL)
    }

    /// Reads the review again behind a notice saying it changed, so the
    /// change itself answers the notice, which stays through that read. A
    /// read already under way does instead.
    fn reload_keeping_notice(&mut self) -> ActionTask {
        let task = if self.refreshing || self.load == LoadState::Loading {
            ActionTask::none()
        } else if self.load == LoadState::Ready
            && !self.discussion_is_busy()
            && self.target.as_ref().is_some_and(|target| {
                self.api
                    .polling_ready(&target.repository.authority(), false)
            })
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
            match (&mut self.load, notice) {
                (LoadState::Failed(message), Some(notice)) => *message = notice,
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
        self.notice = None;
        self.start_load()
    }

    fn start_load(&mut self) -> ActionTask {
        let Some(target) = self.target.clone() else {
            return ActionTask::none();
        };
        self.last_refresh = Some(Instant::now());
        self.load_generation = self.load_generation.wrapping_add(1);
        self.pages.hidden_reread = true;
        self.viewed_after_load.clear();
        self.pages.loading = false;
        let generation = self.generation;
        let load = self.load_generation;
        let cancellation = self.cancellation.clone();
        let api = Arc::clone(&self.api);
        let git = self.git.clone();
        let previous = self.loaded_snapshot.clone();
        ActionTask::perform(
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
        )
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
            self.notice = None;
        }
        self.read_error = None;
        let entries_changed = self
            .files
            .iter()
            .map(|f| &f.entry)
            .ne(loaded.entries.iter());
        let previous: HashMap<RepoPath, (bool, ViewedSync)> = self
            .files
            .drain(..)
            .map(|file| (file.entry.path, (file.viewed, file.sync)))
            .collect();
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
        if authority_changed {
            self.viewed_cancellation.cancel();
            self.viewed_cancellation = CancellationToken::new();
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
            self.pages.revalidate.clear();
            self.pages.error = None;
        }
        self.files = join_files(&loaded.entries, &loaded.files);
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
        let mut verify_later_marks = false;
        for file in &mut self.files {
            if !authority_changed
                && let Some((viewed, sync)) = previous.get(&file.entry.path)
                && (*sync == ViewedSync::Pending
                    || self.viewed_after_load.contains(&file.entry.path)
                    || file.sync == ViewedSync::Unknown)
            {
                file.viewed = *viewed;
                if *sync == ViewedSync::Unverified
                    && file.sync == ViewedSync::Unknown
                    && !self.viewed_after_load.contains(&file.entry.path)
                {
                    // A fresh first page cannot verify an uncertain write on
                    // a later page. Keep its optimistic mark while rereading
                    // pagination, including pages completed before the write.
                    verify_later_marks = true;
                } else {
                    // Settled later marks came from a page read, which
                    // recorded the page to reread now that they may be stale.
                    if file.sync == ViewedSync::Unknown
                        && *sync == ViewedSync::Settled
                        && !self.viewed_after_load.contains(&file.entry.path)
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
        self.cache_dirty |= authority_changed
            || entries_changed
            || self
                .files
                .iter()
                .any(|file| previous.get(&file.entry.path) != Some(&(file.viewed, file.sync)));
        self.files_truncated = loaded.files.truncated;
        self.rebuild_rows();
        if authority_changed {
            self.authority_revision = self.authority_revision.wrapping_add(1);
        }
        self.context = Some(loaded.context.clone());
        self.range = Some(loaded.range.clone());
        self.load = LoadState::Ready;
        if self.selected.is_none()
            && let Some(path) = self.restore_selection.take()
        {
            self.select_file(path);
        }
        if self.files_truncated {
            self.notice = Some(
                "GitHub listed only part of this pull request; viewed marks past that point are not shown."
                    .into(),
            );
        }
        if let Some(selected) = self.selected.clone() {
            match self.file_index(&selected) {
                Some(index) if basis_changed => self.emit_open(index),
                Some(_) => {}
                None => {
                    self.selected = None;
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
        if self.file_list_mode == FileListMode::Flat {
            self.rows.retain(|row| row.file.is_some());
            for row in &mut self.rows {
                row.depth = 0;
                row.label = row.path.display().into_owned().into_boxed_str();
            }
            self.rows.sort_by(|a, b| a.path.cmp(&b.path));
        }
    }

    /// Wrap once through the displayed ordering, including collapsed folders.
    fn next_unviewed(&mut self) {
        let files: Vec<usize> = self.rows.iter().filter_map(|row| row.file).collect();
        let start = self
            .selected
            .as_ref()
            .and_then(|path| {
                files
                    .iter()
                    .position(|index| self.files[*index].entry.path == *path)
            })
            .map_or(0, |index| index + 1);
        let next = (0..files.len())
            .map(|offset| files[(start + offset) % files.len()])
            .find(|index| !self.files[*index].viewed);
        if let Some(index) = next {
            if self.files[index].sync == ViewedSync::Unknown {
                self.pages.wanted = Some(self.files[index].entry.path.clone());
                self.pages.seek_unviewed = true;
            } else {
                self.select_file(self.files[index].entry.path.clone());
            }
        } else {
            self.pages.seek_unviewed = false;
            self.pages.wanted = None;
        }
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
        let Some(index) = self.file_index(&path) else {
            return;
        };
        self.collapsed_directories
            .retain(|directory| !path.as_path().starts_with(directory.as_path()));
        self.pages.seek_unviewed = false;
        self.pages.wanted = None;
        self.selected = Some(path);
        self.reveal_selected_file();
        self.cache_dirty = true;
        self.emit_open(index);
    }

    fn emit_open(&mut self, index: usize) {
        let Some(range) = &self.range else {
            return;
        };
        let entry = &self.files[index].entry;
        self.effects.push(Effect::OpenFile {
            path: entry.path.clone(),
            old_path: entry.old_path.clone(),
            basis: range.basis(),
        });
    }

    fn reveal_selected_file(&mut self) {
        let Some(selected) = &self.selected else {
            return;
        };
        let displayed = self.displayed_file_rows(&directory_tallies(&self.rows, &self.files));
        let Some(position) = displayed
            .iter()
            .position(|index| self.rows[*index].path == *selected)
        else {
            return;
        };
        self.reveal_row = Some((position, self.rows[displayed[position]].depth));
    }

    /// Moves the selection through the tree's file rows. With nothing
    /// selected, forward selects the first file and backward the last.
    fn step_file(&mut self, direction: isize) {
        let files: Vec<usize> = self.rows.iter().filter_map(|row| row.file).collect();
        if files.is_empty() {
            return;
        }
        let current = self
            .selected
            .as_ref()
            .and_then(|path| self.file_index(path))
            .and_then(|index| files.iter().position(|file| *file == index));
        let visible = |index: &&usize| !self.hide_viewed || !self.files[**index].viewed;
        let next = if direction > 0 {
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
        let Some(&index) = next else {
            return;
        };
        if self.selected.as_ref() == Some(&self.files[index].entry.path) {
            return;
        }
        self.select_file(self.files[index].entry.path.clone());
    }

    /// Optimistic marks settle one bounded aliased mutation chunk at a time.
    /// Each chunk checks the captured authority and yields progress to the UI.
    /// GitHub cannot make that read and the following mutation atomic.
    fn set_viewed(&mut self, indices: Vec<usize>, viewed: bool) -> ActionTask {
        if indices
            .iter()
            .any(|index| self.files[*index].sync == ViewedSync::Unknown)
        {
            self.notice = Some(
                "Viewed state is still loading. Wait for the remaining files, then try again."
                    .into(),
            );
            self.pages.error = None;
            self.pages.hydrate_all = true;
            return ActionTask::none();
        }
        let (Some(target), Some(context)) = (&self.target, &self.context) else {
            return ActionTask::none();
        };
        let mut paths = Vec::new();
        for index in indices {
            let file = &mut self.files[index];
            if matches!(file.sync, ViewedSync::Pending | ViewedSync::Unknown)
                || file.viewed == viewed
            {
                continue;
            }
            file.viewed = viewed;
            file.sync = ViewedSync::Pending;
            self.pages.revalidate.remove(&file.entry.path);
            paths.push(file.entry.path.clone());
        }
        if paths.is_empty() {
            return ActionTask::none();
        }
        self.cache_dirty = true;
        let repository = target.repository.clone();
        let pull_request_id = context.pull_request_id.clone();
        let authority = discussion::Authority {
            target: target.clone(),
            context: context.clone(),
            merge_base: self.range.as_ref().map(|range| range.merge_base.clone()),
        };
        let git = self.git.clone();
        let api = Arc::clone(&self.api);
        let cancellation = self.viewed_cancellation.clone();
        let generation = self.generation;
        let authority_revision = self.authority_revision;
        let total = paths.len();
        let chunks: Vec<Vec<RepoPath>> = paths
            .chunks(crate::github::VIEWED_BATCH_SIZE)
            .map(<[RepoPath]>::to_vec)
            .collect();
        let stream = iced::futures::stream::unfold(
            (
                chunks.into_iter(),
                None::<String>,
                ViewedShortfall::default(),
                false,
            ),
            move |(mut chunks, refused, mut shortfall, finished)| {
                let api = api.clone();
                let git = git.clone();
                let authority = authority.clone();
                let cancellation = cancellation.clone();
                let repository = repository.clone();
                let pull_request_id = pull_request_id.clone();
                async move {
                    let paths = match chunks.next() {
                        Some(paths) => paths,
                        // A single file's own notice already says it all.
                        None if total > 1 && !shortfall.is_empty() && !finished => {
                            return Some((
                                Action::ViewedBatchSummary {
                                    generation,
                                    authority_revision,
                                    shortfall: shortfall.clone(),
                                    total,
                                },
                                (chunks, refused, shortfall, true),
                            ));
                        }
                        None => return None,
                    };
                    let lost = paths.clone();
                    let result = tokio::task::spawn_blocking(move || {
                        let mut refused = refused;
                        if cancellation.is_cancelled() { refused = Some("The review revision changed before this chunk was sent.".into()); }
                        if refused.is_none()
                            && let Err(failure) = discussion::verify_authority(api.as_ref(), git.as_ref(), &authority, &cancellation) {
                                refused = Some(match failure {
                                    discussion::Outcome::Refused(message) | discussion::Outcome::Unknown(message) => message,
                                    discussion::Outcome::Applied => unreachable!(),
                                });
                            }
                        if refused.is_none() && !api.polling_ready(&repository.authority(), false) {
                            refused = Some("GitHub polling is paused after a failure or rate limit. Retry after the reset.".into());
                        }
                        let results: Vec<(RepoPath, bool, ViewedOutcome)> = if let Some(message) = &refused {
                            paths.into_iter().map(|path| (path, viewed, ViewedOutcome::NotApplied(message.clone()))).collect()
                        } else {
                            let names: Vec<String> = paths.iter().map(|path| path.display().into_owned()).collect();
                            let mut outcomes: HashMap<_, _> = api.set_files_viewed(&repository, &pull_request_id, &names, viewed, &cancellation).into_iter().collect();
                            paths.into_iter().map(|path| {
                                let outcome = outcomes.remove(path.display().as_ref()).map(viewed_outcome)
                                    .unwrap_or_else(|| ViewedOutcome::Unknown("GitHub omitted this file from the batch response".into()));
                                (path, viewed, outcome)
                            }).collect()
                        };
                        (results, refused)
                    }).await;
                    let (results, refused) = result.unwrap_or_else(|error| {
                        let message = error.to_string();
                        (
                            lost.into_iter()
                                .map(|path| (path, viewed, ViewedOutcome::Unknown(message.clone())))
                                .collect(),
                            Some(message),
                        )
                    });
                    for (_, _, outcome) in &results {
                        shortfall.record(outcome);
                    }
                    Some((
                        Action::ViewedApplied {
                            generation,
                            authority_revision,
                            results,
                        },
                        (chunks, refused, shortfall, false),
                    ))
                }
            },
        );
        ActionTask::run(stream, |action| action)
    }

    /// The header row: which pull request is under review and the controls
    /// that act on it as a whole. It keeps the height of the toolbar beside
    /// it, so the title, which needs more room than a toolbar row has, reads
    /// in [`Self::summary`] beneath it instead of being elided to a few
    /// letters between the controls.
    pub fn header<'a>(&'a self, modal_open: bool, preparing_checkout: bool) -> Element<'a, Action> {
        let Some(target) = &self.target else {
            return widget::Space::new().into();
        };
        let pull_request = &target.pull_request;
        let state = WorktreePullRequestState::from_github(pull_request);
        let shown = state.unwrap_or(WorktreePullRequestState::Open);
        let (icon, state_label) = (shown.icon(), shown.label());
        let tone = design::Tone::Themed(
            state.map_or(design::muted_icon_color, WorktreePullRequestState::tone),
        );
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
                design::heading(format!("#{}", pull_request.number))
                    .wrapping(iced::widget::text::Wrapping::None)
                    .into(),
            ])
            .spacing(space::S)
            .align_y(Alignment::Center),
            format!(
                "{state_label} pull request #{} in {}/{}",
                pull_request.number, target.repository.owner, target.repository.name
            ),
        );
        let busy = self.refreshing || self.load == LoadState::Loading;
        // The review reads itself again on its own, so there is no control
        // for it, only this spinner while a read runs. It has a permanent
        // slot: mounting it only while busy would move the named controls
        // after it by an index, and iced reconciles named children by the
        // index their name held last frame.
        let activity: Element<'_, Action> = widget::container(if busy {
            crate::ui_controls::activity_spinner(14.0, design::muted_icon_color)
        } else {
            widget::Space::new().into()
        })
        .center(Length::Fixed(ROW_ICON_WIDTH))
        .into();
        let checkout = match self.checkout_guidance() {
            Some(guidance) => icon_button(Icon::Branch, guidance).focus_stop(),
            None => icon_button(Icon::Branch, "Check out pull request").on_press_maybe(
                (!modal_open
                    && !busy
                    && !preparing_checkout
                    && !self.existing_checkout.busy()
                    && self.context.is_some()
                    && self.range.is_some())
                .then(|| self.fenced(Action::Checkout)),
            ),
        };
        let mut controls: Vec<Element<'_, Action>> = vec![
            checkout.id(self.question_ids.checkout.clone()).into(),
            icon_button(Icon::PopOut, "Open on GitHub")
                .on_press_maybe((!modal_open).then(|| Action::OpenUrl(pull_request.url.clone())))
                .into(),
            icon_button(Icon::Close, "Close review")
                .on_press_maybe((!modal_open).then_some(Action::Close))
                .into(),
        ];
        if self.cache_save_error && self.drafts_need_save() {
            controls.insert(
                0,
                crate::ui_controls::button::secondary("Retry saving draft")
                    .on_press_maybe((!modal_open).then(|| self.fenced(Action::RetryCacheSave)))
                    .into(),
            );
        }
        let controls = crate::ui_controls::toolbar_actions(controls);
        widget::row::with_children(vec![
            identity,
            widget::Space::new().width(Length::Fill).into(),
            activity,
            controls,
        ])
        .spacing(space::S)
        .align_y(Alignment::Center)
        .padding(Padding::from([0.0, space::M]))
        .height(design::HEADER_CONTENT_HEIGHT)
        .width(Length::Fill)
        .into()
    }

    /// What is under review, in full: the title given the room to wrap, who
    /// proposes merging which branch into which, and the review entry point.
    pub fn summary<'a>(&'a self, modal_open: bool) -> Element<'a, Action> {
        let Some(target) = &self.target else {
            return widget::Space::new().into();
        };
        let pull_request = &target.pull_request;
        let title = crate::interaction::tooltip(
            crate::ui_controls::FadeText::heading(pull_request.title.as_str())
                .lines(SUMMARY_TITLE_LINES)
                .width(Length::Fill),
            pull_request.title.as_str(),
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
                crate::ui_controls::FadeText::caption(detail.clone())
                    .edge(crate::ui_controls::FadeEdge::Middle)
                    .width(Length::Fill),
                detail,
            ),
        ];
        if let Some(viewer) = &self.cached_viewer {
            rows.push(
                design::caption(format!("Cached for {viewer} · read only"))
                    .class(cosmic::theme::Text::Custom(design::warning_text))
                    .wrapping(iced::widget::text::Wrapping::Word)
                    .into(),
            );
        }
        rows.push(
            widget::row::with_children(vec![
                crate::ui_controls::FadeText::caption(self.progress_label())
                    .width(Length::Fill)
                    .into(),
                self.review_control(modal_open),
            ])
            .spacing(space::M)
            .align_y(Alignment::Center)
            .padding(Padding {
                top: space::S,
                ..Padding::ZERO
            })
            .into(),
        );
        if let Some(confirmation) = self.existing_checkout_view(modal_open) {
            rows.push(confirmation);
        }
        widget::column::with_children(rows)
            .spacing(space::XS)
            .padding(Padding::from([space::M, space::M]))
            .width(Length::Fill)
            .into()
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
        let notice = self.pane_notice(modal_open);
        match self.discussion_notice(modal_open) {
            Some(discussion) => widget::column::with_children(vec![discussion, notice])
                .width(Length::Fill)
                .into(),
            None => notice,
        }
    }

    fn pane_notice(&self, modal_open: bool) -> Element<'_, Action> {
        let retry = (!modal_open && !self.refreshing).then_some(Action::Refresh);
        let failure = match (&self.load, &self.read_error) {
            (LoadState::Failed(message), _) => {
                Some(format!("Couldn’t load this pull request. {message}"))
            }
            (LoadState::Ready, Some(message)) => Some(format!(
                "Couldn’t read this pull request again; showing what was read before. {message}"
            )),
            _ => None,
        };
        let rows: Vec<Element<'_, Action>> = failure
            .map(|message| {
                // A rate limit holds every read until it lifts, which the
                // reason says; the review is read again then on its own.
                let limited = self.target.as_ref().is_some_and(|target| {
                    self.api
                        .polling_rate_limit(&target.repository.authority())
                        .is_some()
                });
                let caption = Cow::Owned(message);
                if limited {
                    Self::notice_row(caption, widget::Space::new())
                } else {
                    Self::notice_row(
                        caption,
                        icon_button(Icon::Refresh, "Try again").on_press_maybe(retry),
                    )
                }
            })
            .into_iter()
            .chain(
                self.notice
                    .as_deref()
                    .filter(|_| !matches!(self.load, LoadState::Failed(_)))
                    .map(|notice| {
                        Self::notice_row(
                            Cow::Borrowed(notice),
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

    fn notice_row<'a>(
        message: Cow<'a, str>,
        action: impl Into<Element<'a, Action>>,
    ) -> Element<'a, Action> {
        widget::container(
            widget::row::with_children(vec![
                design::caption(message)
                    .wrapping(iced::widget::text::Wrapping::Word)
                    .width(Length::Fill)
                    .into(),
                action.into(),
            ])
            .align_y(Alignment::Center)
            .spacing(space::S)
            .padding(Padding::from([space::XS, space::M])),
        )
        .width(Length::Fill)
        .into()
    }

    /// The file tree with a viewed mark per file and a tri-state mark per
    /// directory. Folders start open and may be folded independently.
    ///
    /// `chords` are the shell's bindings for the review's commands, which the
    /// controls that run them show in their tooltips.
    pub fn file_list(
        &self,
        modal_open: bool,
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
                    (!modal_open && self.files.iter().any(|file| !file.viewed))
                        .then_some(Action::NextUnviewed),
                )
                .into(),
        ]);
        let viewed = self.files.iter().filter(|file| file.viewed).count();
        let toolbar = widget::row::with_children(vec![
            design::caption(format!("{viewed}/{} viewed", self.files.len()))
                .width(Length::Fill)
                .into(),
            controls,
        ])
        .align_y(Alignment::Center)
        .padding([0.0, space::M]);
        let unknown = self
            .files
            .iter()
            .filter(|file| file.sync == ViewedSync::Unknown)
            .count();
        // Keep the scrollable in a stable child slot when pagination finishes
        // or fails. Moving it within the column discards its scroll state.
        let mut status = Vec::new();
        if unknown > 0 {
            status.push(design::caption(format!("{unknown} viewed states not loaded")).into());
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
        widget::column::with_children(vec![
            toolbar.into(),
            widget::container(widget::column::with_children(status)).into(),
            list,
        ])
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
    }

    fn clamp_file_viewport(&mut self) {
        let tallies = directory_tallies(&self.rows, &self.files);
        let displayed = self.displayed_file_rows(&tallies);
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

    fn displayed_file_rows(&self, tallies: &[(usize, usize, usize)]) -> Vec<usize> {
        visible_review_rows(&self.rows, &self.collapsed_directories)
            .filter(|(index, row)| {
                !self.hide_viewed
                    || match row.file {
                        Some(file) => !self.files[file].viewed,
                        None => tallies[*index].0 != tallies[*index].1,
                    }
            })
            .map(|(index, _)| index)
            .collect()
    }

    fn file_scrollable(
        &self,
        modal_open: bool,
        height: f32,
        toggle_viewed: Option<&str>,
    ) -> Element<'_, Action> {
        let tallies = directory_tallies(&self.rows, &self.files);
        let mut rows: Vec<crate::sticky_tree::Row<'_, Action>> = Vec::new();
        let displayed = self.displayed_file_rows(&tallies);
        let window = file_pages::window_rows(&self.rows, &displayed, self.pages.offset, height);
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
                Some(file) => self.file_row(row, &self.files[file], modal_open, toggle_viewed),
                None => {
                    let (viewed, total, unknown) = tallies[index];
                    self.directory_row(row, viewed, total, unknown, modal_open)
                }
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
                        .padding(Padding::from([space::S, space::M]))
                        .into(),
                });
            }
        }
        let count = displayed.len();
        crate::interaction::report_scroll_when(
            widget::scrollable(
                widget::container(crate::sticky_tree::rows(rows, design::DENSE_ROW_HEIGHT))
                    .padding(design::with_vertical_rail(Padding::from([
                        space::XS,
                        space::S,
                    ])))
                    .width(Length::Fill),
            )
            .id(self.file_scroll_id.clone())
            .class(cosmic::style::iced::Scrollable::Minimal)
            .width(Length::Fill)
            .height(Length::Fill),
            (self.pages.offset, self.pages.height),
            &self.pages.scroll_seen,
            move |now, known| file_pages::rebuilds(now, known, count),
            |offset, height| Action::FilePage(file_pages::PageAction::Viewport { offset, height }),
        )
    }

    fn file_row<'a>(
        &'a self,
        row: &'a Row,
        file: &'a ReviewFile,
        modal_open: bool,
        toggle_viewed: Option<&str>,
    ) -> Element<'a, Action> {
        let selected = self.selected.as_ref() == Some(&row.path);
        let counts = line_change_counts(file.entry.added_lines, file.entry.removed_lines);
        let mut trailing: Vec<Element<'a, Action>> = Vec::with_capacity(3);
        if let Some(letter) = change_letter(&file.entry.kind) {
            trailing.push(
                design::caption(letter)
                    .class(cosmic::theme::Text::Custom(change_text_style(
                        &file.entry.kind,
                    )))
                    .into(),
            );
        }
        if !counts.is_empty() {
            trailing.push(crate::ui_controls::change_counts(&counts));
        }
        let (comments, unresolved) = self.discussion_counts(&row.path.display());
        if comments > 0 {
            trailing.push(
                widget::tooltip(
                    design::caption(if unresolved > 0 {
                        format!("{comments} · {unresolved} open")
                    } else {
                        format!("{comments}")
                    }),
                    design::caption(format!(
                        "{comments} comments, {unresolved} unresolved threads"
                    )),
                    widget::tooltip::Position::Top,
                )
                .into(),
            );
        }
        trailing.push(viewed_control(
            Mark::from_file(file),
            if file.sync == ViewedSync::Unknown {
                "Viewed state not loaded"
            } else {
                "Mark viewed"
            },
            "Mark not viewed",
            // The shortcut marks the file the review shows.
            toggle_viewed.filter(|_| selected),
            self.context.is_some() && file.sync != ViewedSync::Pending && !modal_open,
            self.fenced(Action::ToggleViewed(row.path.clone())),
        ));
        let name = crate::ui_controls::file_label(&*row.label).width(Length::Fill);
        let name: Element<'a, Action> = if file.viewed {
            name.class(cosmic::theme::Text::Custom(design::muted_text))
                .into()
        } else {
            name.into()
        };
        let content = widget::row::with_children(vec![
            widget::Space::new()
                .width(Length::Fixed(f32::from(
                    u16::try_from(row.depth)
                        .unwrap_or(u16::MAX)
                        .saturating_mul(TREE_INDENT),
                )))
                .into(),
            widget::container(crate::file_icon::icon(row.path.as_path()))
                .center_x(Length::Fixed(ROW_ICON_WIDTH))
                .into(),
            name,
            widget::row::with_children(trailing)
                .spacing(space::S)
                .align_y(Alignment::Center)
                .into(),
        ])
        .spacing(space::XS)
        .align_y(Alignment::Center)
        .height(Length::Fill);
        button::custom(content)
            .class(sidebar_button_style(selected))
            .name(format!("Review {}", row.path.display()))
            .selected(selected)
            .padding([0.0, space::XS])
            .height(Length::Fixed(design::DENSE_ROW_HEIGHT))
            .width(Length::Fill)
            .on_press_maybe((!modal_open).then(|| Action::SelectFile(row.path.clone())))
            .into()
    }

    fn directory_row<'a>(
        &'a self,
        row: &'a Row,
        viewed: usize,
        total: usize,
        unknown: usize,
        modal_open: bool,
    ) -> Element<'a, Action> {
        let mark = if unknown > 0 {
            Mark::Mixed
        } else {
            Mark::from_tally(viewed, total)
        };
        let collapsed = self.collapsed_directories.contains(&row.path);
        let content = widget::row::with_children(vec![
            widget::Space::new()
                .width(Length::Fixed(f32::from(
                    u16::try_from(row.depth)
                        .unwrap_or(u16::MAX)
                        .saturating_mul(TREE_INDENT),
                )))
                .into(),
            widget::container(crate::file_icon::folder(!collapsed))
                .center_x(Length::Fixed(ROW_ICON_WIDTH))
                .into(),
            crate::ui_controls::file_label(&*row.label)
                .width(Length::Fill)
                .into(),
        ])
        .spacing(space::XS)
        .align_y(Alignment::Center)
        .height(Length::Fill);
        let folder = button::custom(content)
            .class(sidebar_button_style(false))
            .name(format!(
                "{} folder {}",
                if collapsed { "Expand" } else { "Collapse" },
                row.path.display()
            ))
            .on_press_maybe((!modal_open).then(|| Action::ToggleDirectory(row.path.clone())))
            .padding([0.0, space::XS])
            .height(Length::Fixed(design::DENSE_ROW_HEIGHT))
            .width(Length::Fill);
        widget::row::with_children(vec![
            folder.into(),
            viewed_control(
                mark,
                "Mark folder viewed",
                "Mark folder not viewed",
                None,
                self.context.is_some() && !modal_open && total > 0 && unknown == 0,
                self.fenced(Action::SetDirectoryViewed {
                    directory: row.path.clone(),
                    viewed: mark != Mark::Checked,
                }),
            ),
        ])
        .align_y(Alignment::Center)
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
        let filtered = |pr: &PullRequest| {
            self.browser_filter
                .matches(pr, self.requests.requested().get(&pr.number))
        };
        let search = self.current_search();
        let searched_numbers: BTreeSet<_> = search
            .into_iter()
            .flat_map(|search| &search.rows)
            .map(|row| row.pull_request.number)
            .collect();
        let mut matches: Vec<&ListedPullRequest> = open
            .iter()
            .filter(|row| {
                let pr = &row.pull_request;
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
                std::cmp::Reverse((row.pull_request.number, row.evidence_order()))
            });
            matches.dedup_by_key(|row| row.pull_request.number);
        }
        matches.retain(|row| filtered(&row.pull_request));
        matches
    }

    fn request_only_rows(&self) -> Vec<&crate::github::review_requests::scan::Requested> {
        let query = self.browser_query.trim().to_lowercase();
        let mut rows = Vec::new();
        if matches!(
            self.browser_filter,
            BrowserFilter::NeedsReview | BrowserFilter::ReRequested
        ) {
            for request in self.requests.requested().values() {
                let entry = &request.entry;
                let listed = self.listed_pull_request(entry.number).is_some();
                if listed
                    || (self.browser_filter == BrowserFilter::ReRequested
                        && request.history
                            != crate::github::review_requests::scan::History::ReRequested)
                    || !(query.is_empty()
                        || entry.title.to_lowercase().contains(&query)
                        || entry.number.to_string() == query.trim_start_matches('#'))
                {
                    continue;
                }
                rows.push(request);
            }
        }
        rows
    }

    pub fn browser<'a>(&'a self, modal_open: bool) -> Element<'a, Action> {
        if self.source.is_none() {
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
                .padding(space::M)
                .into();
        }
        let query = self.browser_query.trim().to_lowercase();
        let search = self.current_search();
        let mut browser_count = 0;
        // How many of the rows are built only in and near view.
        let mut windowed = 0;
        let mut has_matching_rows = false;
        let mut rows: Vec<Element<'a, Action>> = match &self.list {
            ListState::Idle | ListState::Loading if search.is_none() => {
                vec![design::caption("Loading pull requests…").into()]
            }
            ListState::Failed(message) if search.is_none() => vec![
                widget::container(
                    widget::column::with_children(vec![
                        design::caption(format!("Couldn’t list pull requests. {message}"))
                            .wrapping(iced::widget::text::Wrapping::Word)
                            .into(),
                    ])
                    // Paused, it lists them as soon as GitHub allows.
                    .push_maybe((!self.list_request.paused).then(|| {
                        crate::ui_controls::button::secondary("Try again")
                            .on_press_maybe((!modal_open).then_some(Action::RetryBrowser))
                    }))
                    .spacing(space::S),
                )
                .padding(Padding::from([space::S, space::M]))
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
                rows.extend(matches[window.clone()].iter().map(|row| {
                    let pull_request = &row.pull_request;
                    let row: Element<'a, Action> = widget::container(browser_row(
                        pull_request,
                        Holds::at(self.browser_held_at, Some(row.read_at)),
                        self.requests.label(pull_request.number),
                        self.target.as_ref().is_some_and(|target| {
                            target.pull_request.number == pull_request.number
                        }),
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
            rows.push(crate::ui_controls::owned(
                entry.number,
                button::custom(widget::column::with_children(vec![
                    design::body(entry.title.as_str()).into(),
                    design::caption(format!(
                        "#{} · {}",
                        entry.number,
                        self.requests
                            .label(entry.number)
                            .unwrap_or("Needs your review")
                    ))
                    .into(),
                ]))
                .class(sidebar_button_style(false))
                .width(Length::Fill)
                .padding([space::XS, space::S])
                .on_press_maybe((!modal_open).then_some(Action::BrowserFenced {
                    generation: self.browser_generation,
                    action: Box::new(Action::OpenNumber(entry.number)),
                })),
            ));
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
                    .padding(Padding::from([space::S, space::M]))
                    .into(),
            );
        }
        let count = browser_count;
        // Scrolling is told only when it would build other rows, not on
        // every frame it moves.
        let list: Element<'a, Action> = BROWSER_ROWS.report_scroll(
            widget::scrollable(
                widget::container(widget::column::with_children(rows))
                    .padding(design::with_vertical_rail(Padding::from([
                        space::XS,
                        space::S,
                    ])))
                    .width(Length::Fill),
            )
            .id(widget::Id::new("pr.browser"))
            .class(cosmic::style::iced::Scrollable::Minimal)
            .width(Length::Fill)
            .height(Length::Fill),
            &self.browser_viewport,
            windowed,
            |offset, height| Action::BrowserViewport { offset, height },
        );
        let controls = widget::column::with_children(vec![
            crate::ui_controls::field::search("Search title, #123, @author", &self.browser_query)
                .on_input(Action::BrowserQuery)
                .into(),
            crate::ui_controls::field::select(
                &BrowserFilter::ALL,
                Some(self.browser_filter as usize),
                Action::BrowserFilterIndex,
            )
            .into(),
            design::caption(if query.is_empty() {
                format!(
                    "{count} matching · {} loaded",
                    match &self.list {
                        ListState::Ready(rows) => rows.len(),
                        _ => 0,
                    }
                )
            } else {
                format!("{count} matching{}", self.browser_query_status())
            })
            .into(),
            widget::container(widget::column::with_children(
                self.requests
                    .status()
                    .map(|status| design::caption(status).into())
                    .into_iter()
                    .collect::<Vec<_>>(),
            ))
            .into(),
        ])
        .spacing(space::S)
        .padding(space::M);
        let mut column = widget::column::with_children(vec![controls.into()]);
        if let Ok(number) = query.trim_start_matches('#').parse::<u64>()
            && number > 0
        {
            column = column.push(
                crate::ui_controls::button::secondary(format!("Open #{number}")).on_press_maybe(
                    (!modal_open).then_some(Action::BrowserFenced {
                        generation: self.browser_generation,
                        action: Box::new(Action::OpenNumber(number)),
                    }),
                ),
            );
        }
        let mut column = column.push(list);
        let search_error =
            self.search_request.error.as_ref().filter(|error| {
                !query.is_empty() && self.list_request.error.as_ref() != Some(*error)
            });
        // The rows stay while a later read fails. The lists read again on
        // their own once GitHub allows it; Try again doesn't wait for the
        // cadence, and isn't offered while GitHub's pacing holds the read.
        let list_error = self
            .list_request
            .error
            .as_ref()
            .map(|error| (error, self.list_request.paused));
        let search_error = search_error.map(|error| (error, self.search_request.paused));
        let read_errors: Vec<_> = list_error.into_iter().chain(search_error).collect();
        if !read_errors.is_empty() {
            let retrying = self.list_request.loading || self.search_request.loading;
            let retryable = read_errors.iter().any(|(_, paused)| !paused);
            column = column.push(Self::browser_error(
                read_errors
                    .into_iter()
                    .map(|(error, _)| Cow::Borrowed(error.as_str())),
                retryable.then(|| (!modal_open && !retrying).then_some(Action::RetryBrowser)),
            ));
        }
        if let Some((number, error)) = &self.open_error {
            column = column.push(Self::browser_error(
                [Cow::Owned(format!("Couldn’t open #{number}. {error}"))],
                Some((!modal_open).then_some(Action::BrowserFenced {
                    generation: self.browser_generation,
                    action: Box::new(Action::OpenNumber(*number)),
                })),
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
                crate::ui_controls::button::secondary("Load more pull requests")
                    .on_press_maybe((!modal_open && !loading).then_some(Action::LoadMore)),
            );
        }
        column.height(Length::Fill).width(Length::Fill).into()
    }
}

impl State {
    /// Why a browser read failed, with Try again when `retry` offers one,
    /// enabled when it holds an action.
    fn browser_error<'a>(
        reasons: impl IntoIterator<Item = Cow<'a, str>>,
        retry: Option<Option<Action>>,
    ) -> Element<'a, Action> {
        let reasons = reasons.into_iter().map(|reason| {
            design::caption(reason)
                .wrapping(iced::widget::text::Wrapping::Word)
                .into()
        });
        widget::container(
            widget::column::with_children(reasons.collect::<Vec<Element<'a, Action>>>())
                .push_maybe(retry.map(|action| {
                    crate::ui_controls::button::quiet("Try again").on_press_maybe(action)
                }))
                .spacing(space::XS),
        )
        .padding(Padding::from([space::XS, space::M]))
        .into()
    }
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
            let result = tokio::task::spawn_blocking(move || {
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
                    .map_err(|error| error.to_string())?;
                    rows.extend(page.pull_requests);
                    cursor = page.next_cursor;
                    if cursor.is_none() {
                        break;
                    }
                }
                Ok(PullRequestPage {
                    pull_requests: rows,
                    next_cursor: cursor,
                })
            })
            .await
            .unwrap_or_else(|error| Err(format!("pull request list task failed: {error}")));
            Action::ListLoaded { generation, result }
        },
        |action| action,
    )
}

fn browser_unix_ms() -> u64 {
    u64::try_from(jiff::Timestamp::now().as_millisecond()).unwrap_or(0)
}

/// Keep the original positions and timestamps unless a page returned that row.
fn merge_browser_rows(rows: &mut Vec<ListedPullRequest>, page: Vec<PullRequest>, read_at: u64) {
    let mut positions: HashMap<_, _> = rows
        .iter()
        .enumerate()
        .map(|(index, row)| (row.pull_request.number, index))
        .collect();
    for pull_request in page {
        let number = pull_request.number;
        let listed = ListedPullRequest::new(pull_request, read_at);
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

/// One pull request in the browser: state glyph, title, and number, author
/// and check status beneath.
fn browser_row<'a>(
    pull_request: &'a PullRequest,
    holds: Holds,
    review_request: Option<&str>,
    selected: bool,
    modal_open: bool,
) -> Element<'a, Action> {
    let last_state = WorktreePullRequestState::from_github(pull_request);
    let state = holds.shown(last_state);
    let status = state
        .map(|state| state.label_in_sentence().to_owned())
        .or_else(|| last_state.map(|state| holds.lapsed_words_in_sentence(Some(state))));
    let checks = if state.is_some() {
        CheckStatus::from_checks(&pull_request.check_summaries())
    } else {
        CheckStatus::Unknown
    };
    let glyph = crate::ui_controls::pull_request_state_glyph(state, ROW_ICON_SIZE);
    let glyph = if state.is_none()
        && let Some(status) = &status
    {
        crate::interaction::tooltip(glyph, status.clone())
    } else {
        glyph
    };
    let mut detail = vec![format!("#{}", pull_request.number)];
    if let Some(author) = &pull_request.author {
        detail.push(author.login.clone());
    }
    if state.is_some()
        && let Some(label) = review_request
    {
        detail.push(label.into());
    }
    // The checks keep their tone on their words, now the glyph has the state.
    let checks: Option<(&str, fn(&cosmic::Theme) -> iced::widget::text::Style)> = match checks {
        CheckStatus::Passing => Some(("Checks passing", design::success_text)),
        CheckStatus::Pending => Some(("Checks pending", design::muted_text)),
        CheckStatus::Failing => Some(("Checks failing", design::destructive_text)),
        CheckStatus::Unknown => None,
    };
    let content = widget::row::with_children(vec![
        widget::container(glyph)
            .center_x(Length::Fixed(ROW_ICON_WIDTH))
            .into(),
        widget::column::with_children(vec![
            crate::ui_controls::fade_text(pull_request.title.as_str())
                .width(Length::Fill)
                .into(),
            {
                let mut facts =
                    vec![crate::ui_controls::FadeText::caption(detail.join(" · ")).into()];
                if let Some((label, tone)) = checks {
                    facts.push(
                        crate::ui_controls::FadeText::caption(format!(" · {label}"))
                            .class(cosmic::theme::Text::Custom(tone))
                            .width(Length::Fill)
                            .into(),
                    );
                }
                widget::row::with_children(facts).into()
            },
        ])
        .width(Length::Fill)
        .into(),
    ])
    .spacing(space::S)
    .align_y(Alignment::Center);
    // Rows are positional: a refresh that inserts or removes a pull request
    // above a held row must not move its press or focus to another number.
    crate::ui_controls::owned(
        pull_request.number,
        button::custom(content)
            .class(sidebar_button_style(selected))
            .name(match status {
                Some(status) => format!(
                    "Review pull request #{} {}, {status}",
                    pull_request.number, pull_request.title
                ),
                None => format!(
                    "Review pull request #{} {}",
                    pull_request.number, pull_request.title
                ),
            })
            .selected(selected)
            .padding([space::XS, space::S])
            .width(Length::Fill)
            .on_press_maybe((!modal_open).then_some(Action::Select(pull_request.number))),
    )
}

/// The three states a viewed mark draws.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mark {
    Unchecked,
    Mixed,
    Checked,
}

impl Mark {
    fn from_file(file: &ReviewFile) -> Self {
        if file.sync == ViewedSync::Unknown {
            return Self::Mixed;
        }
        if file.viewed {
            Self::Checked
        } else {
            Self::Unchecked
        }
    }

    fn from_tally(viewed: usize, total: usize) -> Self {
        if total == 0 || viewed == 0 {
            Self::Unchecked
        } else if viewed == total {
            Self::Checked
        } else {
            Self::Mixed
        }
    }
}

fn viewed_control<'a>(
    mark: Mark,
    label_when_unchecked: &'static str,
    label_when_checked: &'static str,
    chord: Option<&str>,
    enabled: bool,
    action: Action,
) -> Element<'a, Action> {
    let (icon, label) = match mark {
        Mark::Unchecked => (Icon::Checkbox, label_when_unchecked),
        Mark::Mixed => (Icon::CheckboxMixed, label_when_unchecked),
        Mark::Checked => (Icon::CheckboxChecked, label_when_checked),
    };
    let control = icon_button(icon, label)
        .chord(chord.map(str::to_owned))
        .on_press_maybe(enabled.then_some(action));
    match mark {
        Mark::Unchecked => control.into(),
        Mark::Mixed | Mark::Checked => control
            .tone(design::Tone::Themed(design::accent_color))
            .into(),
    }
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

/// Per row, `(viewed, total)` files beneath a directory; `(0, 0)` for files.
///
/// One pass with a stack of open directories, so a tree of hundreds of files
/// costs hundreds of steps per frame rather than directories times files.
fn directory_tallies(rows: &[Row], files: &[ReviewFile]) -> Vec<(usize, usize, usize)> {
    let mut tallies = vec![(0usize, 0usize, 0usize); rows.len()];
    let mut open: Vec<(usize, usize)> = Vec::new();
    for (index, row) in rows.iter().enumerate() {
        while open.last().is_some_and(|(_, depth)| *depth >= row.depth) {
            open.pop();
        }
        match row.file {
            Some(file) => {
                let viewed = usize::from(files[file].viewed);
                for (directory, _) in &open {
                    let tally = &mut tallies[*directory];
                    tally.0 += viewed;
                    tally.1 += 1;
                    tally.2 += usize::from(files[file].sync == ViewedSync::Unknown);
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
        if row.file.is_none() && collapsed.contains(&row.path) {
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
    build_file_tree(&paths)
        .into_iter()
        .map(|entry| Row {
            label: entry.path.file_name().into_owned().into_boxed_str(),
            file: if entry.directory {
                None
            } else {
                index.get(&entry.path).copied()
            },
            depth: entry.depth,
            path: entry.path,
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
        // Validation and process failures never reached GitHub; anything else
        // may have.
        Err(
            error @ (crate::github::GitHubError::Validation(_)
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

/// The whole load, on the blocking pool: GitHub's view of the pull request,
/// then the fetch that brings its objects here, then the file list from the
/// fetched range. A head that moves between the two is re-read once.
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

fn load_review(
    api: &dyn GitHubReviewApi,
    git: &dyn crate::repository::PullRequestGit,
    target: &ReviewTarget,
    previous: Option<&Loaded>,
    cancellation: &CancellationToken,
) -> Result<Loaded, String> {
    let key = PullRequestKey::new(target.repository.clone(), target.pull_request.number)
        .map_err(|error| error.to_string())?;
    // The context query fences the expensive Git lane. Unchanged revisions
    // need only fresh viewed/conversation data, never another fetch or diff.
    let initial = api
        .review_refresh(&key, cancellation)
        .map_err(|error| error.to_string())?;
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
        if let Some(metadata) = initial.metadata {
            pull_request.title = metadata.title;
            pull_request.body = metadata.body;
            pull_request.state = metadata.state;
            pull_request.is_draft = metadata.is_draft;
            pull_request.base_ref_name = metadata.base_ref_name;
            pull_request.head_ref_name = metadata.head_ref_name;
            pull_request.updated_at = metadata.updated_at;
            pull_request.review_decision = metadata.review_decision;
        }
        return Ok(Loaded {
            context: initial.context,
            pull_request,
            discussion_stamp,
            files: PullRequestFiles {
                files: page.files,
                truncated: false,
            },
            next_file_cursor: page.next_cursor,
            ..previous.clone()
        });
    }
    let mut initial = Some(initial);
    let remote = git
        .matching_remote(&target.worktree, &target.repository, cancellation)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| {
            format!(
                "No Git remote in this worktree points at {}/{}.",
                target.repository.owner, target.repository.name
            )
        })?;
    let mut attempts = 0;
    let (pull_request, context, page, range, discussion_stamp) = loop {
        let snapshot = match initial.take() {
            Some(snapshot) => snapshot,
            None => api
                .review_refresh(&key, cancellation)
                .map_err(|error| error.to_string())?,
        };
        let context = snapshot.context;
        let files = snapshot.files;
        let discussion_stamp = snapshot.metadata.map(|metadata| metadata.updated_at);
        let pull_request = api
            .pull_request(&key, cancellation)
            .map_err(|error| error.to_string())?;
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
        let head = Oid::parse(context.head_oid.as_str()).map_err(|error| error.to_string())?;
        match git.fetch_pull_request_range(
            &target.worktree,
            &remote,
            target.pull_request.number,
            &base_branch,
            &head,
            cancellation,
        ) {
            Ok(range) if range.base_tip.as_str() == context.base_oid => {
                break (pull_request, context, files, range, discussion_stamp);
            }
            Ok(_) | Err(RepositoryError::PullRequestHeadMoved { .. }) if attempts == 0 => {
                attempts += 1;
            }
            Ok(_) => {
                return Err(
                    "The pull request base moved while loading. It’s read again shortly.".into(),
                );
            }
            Err(error) => return Err(error.to_string()),
        }
    };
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
    pub submitted: std::sync::Mutex<Vec<crate::github::SubmitReviewRequest>>,
    pub context: std::sync::Mutex<Option<ReviewContext>>,
    pub context_calls: std::sync::atomic::AtomicUsize,
    pub page: std::sync::Mutex<Option<crate::github::PullRequestFilePage>>,
    pub batch_calls: std::sync::atomic::AtomicUsize,
    pub replies: std::sync::Mutex<Vec<crate::github::ReplyToThreadRequest>>,
    pub discarded: std::sync::Mutex<Vec<String>>,
    pub merge_base: std::sync::Mutex<Option<String>>,
    pub search_pages: std::sync::Mutex<std::collections::VecDeque<PullRequestPage>>,
    pub searches: std::sync::Mutex<Vec<(String, Option<String>)>>,
}

#[cfg(any(test, feature = "test-support"))]
impl ScriptedApi {
    pub(crate) fn new() -> Self {
        Self {
            viewed: std::sync::Mutex::new(Vec::new()),
            viewed_outcome: std::sync::Mutex::new(ReviewMutationOutcome::Applied(())),
            conversation: std::sync::Mutex::new(Default::default()),
            conversation_error: Default::default(),
            submitted: std::sync::Mutex::new(Vec::new()),
            context: Default::default(),
            context_calls: Default::default(),
            page: Default::default(),
            batch_calls: Default::default(),
            replies: Default::default(),
            discarded: Default::default(),
            merge_base: Default::default(),
            search_pages: Default::default(),
            searches: Default::default(),
        }
    }
}

#[cfg(any(test, feature = "test-support"))]
impl GitHubReviewApi for ScriptedApi {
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
        _comment_id: &str,
        _body: &str,
        _cancellation: &CancellationToken,
    ) -> Result<ReviewMutationOutcome<crate::github::PullRequestComment>, crate::github::GitHubError>
    {
        unreachable!()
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
            result,
        }
    }

    /// Shows `target` as a loaded review, idle and last read a full interval
    /// ago, so it is due its next read.
    pub fn ready_due_review(state: &mut State, target: ReviewTarget) {
        state.target = Some(target);
        state.load = LoadState::Ready;
        state.refreshing = false;
        state.force_conversation = false;
        state.last_refresh = Some(Instant::now() - REVIEW_REFRESH_INTERVAL);
    }

    pub fn ready_due_browser(state: &mut State) {
        drop(state.update(Action::ListLoaded {
            generation: state.list_request.generation,
            result: Ok(PullRequestPage {
                pull_requests: Vec::new(),
                next_cursor: None,
            }),
        }));
        state.list_request.last_refresh = Some(Instant::now() - Duration::from_secs(31));
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::test_support::*;
    use super::*;
    use crate::github::RemoteValue;

    fn listed(number: u64) -> ListedPullRequest {
        ListedPullRequest::new(pull_request(number), browser_unix_ms())
    }

    /// A long title takes the summary's three lines and no more, the last
    /// fading where it runs out, while a short one keeps its own height.
    #[test]
    fn summary_title_is_held_to_its_lines() {
        use cosmic::iced::Size;
        use cosmic::iced::advanced::{layout, widget::Tree};

        let height = |title: &'static str| {
            let mut title: Element<'_, ()> = crate::ui_controls::FadeText::heading(title)
                .lines(SUMMARY_TITLE_LINES)
                .width(Length::Fill)
                .into();
            let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
            let mut tree = Tree::new(title.as_widget());
            title
                .as_widget_mut()
                .layout(
                    &mut tree,
                    &renderer,
                    &layout::Limits::new(Size::ZERO, Size::new(160.0, 1000.0)),
                )
                .size()
                .height
        };
        let line = height("Fix it");
        assert!(line > 0.0);
        let long = height(
            "Pack my box with five dozen liquor jugs. Sphinx of black quartz, \
             judge my vow. The five boxing wizards jump quickly over the lazy dog.",
        );
        assert_eq!(long, SUMMARY_TITLE_LINES as f32 * line);
    }

    fn open_with(state: &mut State, loaded: Loaded) {
        drop(state.update(Action::Open(target(1))));
        finish_load(state, loaded);
    }

    #[test]
    fn a_listed_review_loads_from_an_ssh_alias_and_checks_its_authority() {
        use crate::github::{GitHubService, ListPullRequestsRequest, PullRequestStateFilter};
        use crate::repository::{CommandSpec, ProcessExecutor, ProcessFailure, ProcessOutput};
        use std::{collections::VecDeque, sync::Mutex};

        struct Sequence(Mutex<VecDeque<(&'static str, &'static str, String)>>);
        impl ProcessExecutor for Sequence {
            fn execute(
                &self,
                command: &CommandSpec,
                _: &CancellationToken,
            ) -> Result<ProcessOutput, ProcessFailure> {
                let (program, argument, stdout) = self.0.lock().unwrap().pop_front().unwrap();
                assert_eq!(command.program, Path::new(program));
                assert!(
                    command.arguments.iter().any(|arg| arg == argument),
                    "{command:?}"
                );
                if argument.starts_with("+refs/") {
                    assert!(command.arguments.iter().any(|arg| arg == "origin"));
                }
                Ok(ProcessOutput {
                    success: true,
                    exit_code: Some(0),
                    signal: None,
                    stdout: stdout.into_bytes(),
                    stderr: vec![],
                })
            }
        }

        let host = "review-remote-casing.invalid";
        let mut pr = serde_json::to_value(pull_request(1)).unwrap();
        pr["url"] = format!("https://{host}/carsonburke/cagents/pull/1").into();
        pr["baseRefOid"] = "b".repeat(40).into();
        let mut refresh_pr = pr.clone();
        refresh_pr["viewerDidAuthor"] = false.into();
        refresh_pr["reviews"] = serde_json::json!({
            "nodes": [], "pageInfo": {"hasNextPage": false, "endCursor": null}
        });
        refresh_pr["files"] = serde_json::json!({
            "nodes": [{"path": "file.rs", "viewerViewedState": "VIEWED"}],
            "pageInfo": {"hasNextPage": false, "endCursor": null}
        });
        let refresh = serde_json::json!({"data": {
            "viewer": {"login": "reviewer"}, "repository": {"pullRequest": refresh_pr}
        }});
        let remote_config =
            "remote.origin.url\ngit@github-work:carsonburke/cagents.git\0".to_owned();
        let repo_view = serde_json::json!({
            "nameWithOwner": "CarsonBurke/Cagents",
            "url": format!("https://{host}/CarsonBurke/Cagents")
        })
        .to_string();
        let ssh_config = format!("hostname {host}\n");
        let executor = Arc::new(Sequence(Mutex::new(VecDeque::from([
            ("git", "config", remote_config.clone()),
            ("gh", "repo", repo_view.clone()),
            ("gh", "list", serde_json::json!([pr.clone()]).to_string()),
            ("gh", "graphql", format!("HTTP/2.0 200 OK\r\n\r\n{refresh}")),
            ("git", "config", remote_config.clone()),
            ("ssh", "github-work", ssh_config.clone()),
            ("ssh", "git", ssh_config.clone()),
            ("gh", "repo", repo_view),
            ("gh", "view", pr.to_string()),
            (
                "git",
                "--git-common-dir",
                "/fixture/review-remote-casing/.git\n".into(),
            ),
            (
                "git",
                "+refs/pull/1/head:refs/cagents/pull/1/head",
                String::new(),
            ),
            (
                "git",
                "refs/cagents/pull/1/head^{commit}",
                format!("{}\n", "a".repeat(40)),
            ),
            (
                "git",
                "+refs/heads/main:refs/cagents/pull/1/base",
                String::new(),
            ),
            (
                "git",
                "refs/cagents/pull/1/base^{commit}",
                format!("{}\n", "b".repeat(40)),
            ),
            ("git", "merge-base", format!("{}\n", "c".repeat(40))),
            ("git", "--name-status", "M\0file.rs\0".into()),
            ("git", "--numstat", "1\t0\tfile.rs\0".into()),
            ("git", "config", remote_config),
            ("ssh", "github-work", ssh_config.clone()),
            ("ssh", "git", ssh_config),
            ("gh", "graphql", format!("HTTP/2.0 200 OK\r\n\r\n{refresh}")),
        ]))));
        let git = RepositoryService::new("git", executor.clone());
        let api = GitHubService::new("gh", executor.clone());
        let worktree = Path::new("/fixture/review-remote-casing");
        let cancellation = CancellationToken::new();
        let remotes = git.remotes(worktree, &cancellation).unwrap();
        let repository = api
            .resolve_repository(worktree, &remotes, &cancellation)
            .unwrap();
        assert_eq!(repository.owner, "CarsonBurke");
        assert_eq!(repository.name, "Cagents");
        let listed = api
            .list(
                &ListPullRequestsRequest {
                    repository: repository.clone(),
                    state: PullRequestStateFilter::Open,
                    limit: 10,
                },
                &cancellation,
            )
            .unwrap();
        assert_eq!(listed.len(), 1);
        let target = ReviewTarget {
            repository,
            worktree: worktree.into(),
            pull_request: Arc::new(listed.into_iter().next().unwrap()),
        };
        let loaded = load_review(&api, &git, &target, None, &cancellation)
            .expect("a listed review must load from its SSH alias");
        discussion::verify_authority(
            &api,
            &git,
            &discussion::Authority {
                target,
                context: loaded.context.clone(),
                merge_base: Some(loaded.range.merge_base.clone()),
            },
            &cancellation,
        )
        .expect("the same alias must verify before a change");
        assert_eq!(loaded.context.viewer, "reviewer");
        assert_eq!(loaded.range.head.as_str(), "a".repeat(40));
        assert_eq!(loaded.entries.len(), 1);
        assert_eq!(loaded.entries[0].path, path("file.rs"));
        assert_eq!(loaded.entries[0].kind, ChangeKind::Modified);
        assert_eq!(loaded.entries[0].added_lines, Some(1));
        assert_eq!(loaded.entries[0].removed_lines, Some(0));
        assert_eq!(
            loaded.files.files[0].viewer_viewed_state,
            FileViewedState::Viewed
        );
        assert!(executor.0.lock().unwrap().is_empty());
    }

    #[test]
    fn unchanged_refresh_never_calls_git_or_rewrites_unchanged_cache() {
        struct NoGit;
        impl crate::repository::ProcessExecutor for NoGit {
            fn execute(
                &self,
                _: &crate::repository::CommandSpec,
                _: &CancellationToken,
            ) -> Result<crate::repository::ProcessOutput, crate::repository::ProcessFailure>
            {
                panic!("unchanged review must not run Git, including fetch or diff");
            }
        }
        let api = ScriptedApi::new();
        let previous = loaded(
            vec![entry("file.rs", ChangeKind::Modified)],
            vec![remote_file("file.rs", true)],
        );
        *api.context.lock().unwrap() = Some(previous.context.clone());
        *api.page.lock().unwrap() = Some(crate::github::PullRequestFilePage {
            files: previous.files.files.clone(),
            next_cursor: None,
            viewer: previous.context.viewer.clone(),
            pull_request_id: previous.context.pull_request_id.clone(),
            head_oid: previous.context.head_oid.clone(),
            base_oid: previous.context.base_oid.clone(),
        });
        let refreshed = load_review(
            &api,
            &RepositoryService::new("git", Arc::new(NoGit)),
            &target(1),
            Some(&previous),
            &CancellationToken::new(),
        )
        .unwrap();
        assert_eq!(
            api.context_calls.load(std::sync::atomic::Ordering::Relaxed),
            1
        );
        let (mut state, _) = state();
        state.target = Some(target(1));
        state.adopt(&previous);
        state.cache_dirty = false;
        state.adopt(&refreshed);
        assert!(!state.cache_dirty);
    }

    #[tokio::test]
    async fn closing_a_pending_review_load_does_not_pause_host_polling() {
        use cosmic::iced::futures::StreamExt;

        struct NeverExecute;
        impl crate::repository::ProcessExecutor for NeverExecute {
            fn execute(
                &self,
                _: &crate::repository::CommandSpec,
                _: &CancellationToken,
            ) -> Result<crate::repository::ProcessOutput, crate::repository::ProcessFailure>
            {
                panic!("closed review must cancel before launching its read");
            }
        }
        let host = "review-cancelled-load-test.invalid";
        let api = Arc::new(crate::github::GitHubService::new(
            "gh",
            Arc::new(NeverExecute),
        ));
        let mut state = State::new(api, RepositoryService::system("git"));
        let mut target = target(1);
        target.repository = GitHubRepoKey::new(host, None, "o", "r").unwrap();
        assert!(crate::github::polling::ready(host, false));
        let task = state.open(target);
        let generation = state.generation;
        drop(state.close());
        assert_ne!(state.generation, generation);

        let mut stream = iced::runtime::task::into_stream(task).unwrap();
        let mut completions = 0;
        while let Some(action) = stream.next().await {
            if let iced::runtime::Action::Output(action) = action {
                assert!(matches!(&action, Action::Loaded { result: Err(_), .. }));
                drop(state.update_inner(action));
                completions += 1;
            }
        }
        assert_eq!(completions, 1);
        assert_eq!(state.load, LoadState::Idle);
        assert!(state.target.is_none());
        assert!(crate::github::polling::ready(host, false));
        assert!(crate::github::polling::ready(host, true));
        assert!(crate::github::polling::rate_limit(host).is_none());
    }

    fn viewed_folder_fixture(viewed: bool) -> (tempfile::TempDir, State, Arc<ScriptedApi>) {
        let dir = tempfile::tempdir().unwrap();
        assert!(
            std::process::Command::new("git")
                .args(["init", "--quiet"])
                .arg(dir.path())
                .status()
                .unwrap()
                .success()
        );
        assert!(
            std::process::Command::new("git")
                .arg("-C")
                .arg(dir.path())
                .args(["remote", "add", "origin", "https://github.com/o/r"])
                .status()
                .unwrap()
                .success()
        );
        let (mut state, api) = state();
        let mut target = target(1);
        target.worktree = dir.path().into();
        state.target = Some(target);
        let files: Vec<_> = (0..200).map(|i| format!("folder/file-{i:03}.rs")).collect();
        let previous = loaded(
            files
                .iter()
                .map(|name| entry(name, ChangeKind::Modified))
                .collect(),
            files
                .iter()
                .map(|name| remote_file(name, !viewed))
                .collect(),
        );
        *api.context.lock().unwrap() = Some(previous.context.clone());
        state.adopt(&previous);
        (dir, state, api)
    }

    #[tokio::test]
    async fn two_hundred_folder_marks_recheck_authority_for_each_of_four_chunks() {
        use cosmic::iced::futures::StreamExt;
        for viewed in [true, false] {
            let (_dir, mut state, api) = viewed_folder_fixture(viewed);
            let task = state.update(Action::SetDirectoryViewed {
                directory: path("folder"),
                viewed,
            });
            let mut stream = iced::runtime::task::into_stream(task).unwrap();
            let mut completions = 0;
            while let Some(action) = stream.next().await {
                if let iced::runtime::Action::Output(action) = action {
                    let Action::ViewedApplied { results, .. } = &action else {
                        panic!("expected one progress receipt per chunk: {action:?}");
                    };
                    assert_eq!(results.len(), 50);
                    assert!(results.iter().all(|(_, value, outcome)| {
                        *value == viewed && matches!(outcome, ViewedOutcome::Applied)
                    }));
                    drop(state.update(action));
                    completions += 1;
                    assert_eq!(
                        state
                            .files
                            .iter()
                            .filter(|file| file.sync == ViewedSync::Settled)
                            .count(),
                        completions * 50
                    );
                }
            }
            assert_eq!(completions, 4);
            assert_eq!(
                api.context_calls.load(std::sync::atomic::Ordering::Relaxed),
                4
            );
            assert_eq!(
                api.batch_calls.load(std::sync::atomic::Ordering::Relaxed),
                4
            );
            assert_eq!(api.viewed.lock().unwrap().len(), 200);
            assert!(
                state
                    .files
                    .iter()
                    .all(|file| file.viewed == viewed && file.sync == ViewedSync::Settled)
            );
        }
    }

    #[tokio::test]
    async fn remote_head_change_between_viewed_chunks_keeps_progress_and_refuses_the_rest() {
        use cosmic::iced::futures::StreamExt;
        for viewed in [true, false] {
            let (_dir, mut state, api) = viewed_folder_fixture(viewed);
            let original_context = state.context.clone().unwrap();
            let task = state.update(Action::SetDirectoryViewed {
                directory: path("folder"),
                viewed,
            });
            let mut stream = iced::runtime::task::into_stream(task).unwrap();
            let mut completions = 0;
            let mut summaries = 0;
            while let Some(action) = stream.next().await {
                if let iced::runtime::Action::Output(action) = action {
                    match &action {
                        Action::ViewedApplied { results, .. } => {
                            completions += 1;
                            assert_eq!(results.len(), 50);
                            assert!(results.iter().all(|(_, value, outcome)| {
                                *value == viewed
                                    && if completions == 1 {
                                        matches!(outcome, ViewedOutcome::Applied)
                                    } else {
                                        matches!(outcome, ViewedOutcome::NotApplied(message)
                                            if message.contains("diff revision changed"))
                                    }
                            }));
                            drop(state.update(action));
                            if completions == 1 {
                                assert!(state.files[..50].iter().all(|file| {
                                    file.viewed == viewed && file.sync == ViewedSync::Settled
                                }));
                                assert!(state.files[50..].iter().all(|file| {
                                    file.viewed == viewed && file.sync == ViewedSync::Pending
                                }));
                                // Only GitHub moves to H2; no local refresh cancels H1.
                                api.context.lock().unwrap().as_mut().unwrap().head_oid =
                                    "d".repeat(40);
                            } else if completions == 2 {
                                // A refused operation must not resume if H1 returns.
                                *api.context.lock().unwrap() = Some(original_context.clone());
                            }
                        }
                        Action::ViewedBatchSummary {
                            shortfall, total, ..
                        } => {
                            assert_eq!(
                                (shortfall.refused, shortfall.unconfirmed, *total),
                                (150, 0, 200)
                            );
                            summaries += 1;
                            drop(state.update(action));
                        }
                        _ => panic!("unexpected viewed operation receipt: {action:?}"),
                    }
                    assert_eq!(state.context.as_ref(), Some(&original_context));
                    assert!(!state.viewed_cancellation.is_cancelled());
                }
            }
            assert_eq!((completions, summaries), (4, 1));
            assert_eq!(
                api.context_calls.load(std::sync::atomic::Ordering::Relaxed),
                2
            );
            assert_eq!(
                api.batch_calls.load(std::sync::atomic::Ordering::Relaxed),
                1
            );
            let recorded = api.viewed.lock().unwrap();
            assert_eq!(recorded.len(), 50);
            assert!(
                state.files[..50]
                    .iter()
                    .zip(recorded.iter())
                    .all(|(file, (path, value))| {
                        file.entry.path.display().as_ref() == path.as_str() && *value == viewed
                    })
            );
            assert!(
                state.files[..50]
                    .iter()
                    .all(|file| { file.viewed == viewed && file.sync == ViewedSync::Settled })
            );
            assert!(
                state.files[50..]
                    .iter()
                    .all(|file| { file.viewed != viewed && file.sync == ViewedSync::Settled })
            );
            let notice = state.notice.as_deref().unwrap();
            assert!(
                notice.starts_with(
                    "150 of 200 files could not be marked. The diff revision changed."
                ),
                "one summary, not a stack of batch notices: {notice}"
            );
            assert_eq!(notice.matches("could not be marked").count(), 1, "{notice}");
        }
    }

    #[test]
    fn unchanged_revision_refreshes_branch_names_and_preserves_loaded_checks() {
        struct CompactRefresh {
            calls: std::sync::atomic::AtomicUsize,
            response: Vec<u8>,
        }
        impl crate::repository::ProcessExecutor for CompactRefresh {
            fn execute(
                &self,
                command: &crate::repository::CommandSpec,
                _: &CancellationToken,
            ) -> Result<crate::repository::ProcessOutput, crate::repository::ProcessFailure>
            {
                assert_eq!(command.program, Path::new("gh"), "must not run Git");
                assert_eq!(
                    self.calls
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed),
                    0,
                    "unchanged review needs only its compact refresh"
                );
                let query = command
                    .arguments
                    .iter()
                    .find_map(|arg| arg.to_str()?.strip_prefix("query="))
                    .expect("compact GraphQL refresh");
                assert!(query.contains("baseRefName"));
                assert!(query.contains("headRefName"));
                assert!(!query.contains("statusCheckRollup"));
                Ok(crate::repository::ProcessOutput {
                    success: true,
                    exit_code: Some(0),
                    signal: None,
                    stdout: self.response.clone(),
                    stderr: vec![],
                })
            }
        }

        let mut previous = loaded(
            vec![entry("file.rs", ChangeKind::Modified)],
            vec![remote_file("file.rs", true)],
        );
        previous.pull_request.status_check_rollup =
            Some(vec![crate::github::PullRequestCheckRollup::StatusContext {
                context: "CI".into(),
                state: RemoteValue("PENDING".into()),
                target_url: None,
                created_at: None,
            }]);
        let mut target = target(1);
        target.repository =
            GitHubRepoKey::new("review-metadata-refresh-test.invalid", None, "o", "r").unwrap();
        previous.pull_request.url =
            Url::parse("https://review-metadata-refresh-test.invalid/o/r/pull/1").unwrap();
        target.pull_request = Arc::new(previous.pull_request.clone());
        let body = serde_json::json!({"data":{
            "viewer":{"login":"me"},
            "repository":{"pullRequest":{
                "id":"PR_1",
                "number":1,
                "title":"Retargeted review",
                "body":"Updated description",
                "state":"OPEN",
                "isDraft":false,
                "headRefName":"renamed-feature",
                "headRefOid":previous.context.head_oid,
                "baseRefName":"release",
                "baseRefOid":previous.context.base_oid,
                "updatedAt":"2026-10-28T00:00:00Z",
                "url":previous.pull_request.url,
                "viewerDidAuthor":false,
                "reviews":{"nodes":[],"pageInfo":{"hasNextPage":false,"endCursor":null}},
                "files":{"nodes":[{"path":"file.rs","viewerViewedState":"VIEWED"}],"pageInfo":{"hasNextPage":false,"endCursor":null}}
            }}
        }});
        let executor = Arc::new(CompactRefresh {
            calls: Default::default(),
            response: format!("HTTP/2.0 200 OK\r\nX-RateLimit-Remaining: 4000\r\n\r\n{body}")
                .into_bytes(),
        });
        let api = crate::github::GitHubService::new("gh", executor.clone());
        let refreshed = load_review(
            &api,
            &RepositoryService::new("git", executor.clone()),
            &target,
            Some(&previous),
            &CancellationToken::new(),
        )
        .unwrap();
        assert_eq!(executor.calls.load(std::sync::atomic::Ordering::Relaxed), 1);
        assert_eq!(refreshed.context, previous.context);
        assert_eq!(refreshed.range, previous.range);
        assert_eq!(refreshed.entries, previous.entries);
        assert_eq!(refreshed.pull_request.base_ref_name, "release");
        assert_eq!(refreshed.pull_request.head_ref_name, "renamed-feature");
        assert_eq!(refreshed.pull_request.title, "Retargeted review");
        // The compact query does not fetch checks; keep the last loaded snapshot.
        assert_eq!(
            refreshed.pull_request.status_check_rollup,
            previous.pull_request.status_check_rollup
        );

        let (mut state, _) = state();
        state.target = Some(target);
        state.adopt(&refreshed);
        let summary = &state.target.as_ref().unwrap().pull_request;
        assert_eq!(summary.base_ref_name, "release");
        assert_eq!(summary.head_ref_name, "renamed-feature");
    }

    #[test]
    fn adopted_metadata_replaces_stale_header() {
        let (mut state, _) = state();
        let mut fresh = loaded(vec![], vec![]);
        fresh.pull_request.title = "Renamed on GitHub".into();
        fresh.pull_request.base_ref_name = "release".into();
        fresh.pull_request.review_decision = Some(RemoteValue("APPROVED".into()));
        open_with(&mut state, fresh.clone());
        assert_eq!(
            *state.target.as_ref().unwrap().pull_request,
            fresh.pull_request
        );
        assert!(metadata_matches_context(
            &fresh.pull_request,
            &fresh.context
        ));
        fresh.pull_request.head_ref_oid = "d".repeat(40);
        assert!(!metadata_matches_context(
            &fresh.pull_request,
            &fresh.context
        ));
    }

    #[test]
    fn cached_review_is_read_only_and_survives_offline_refresh() {
        let (mut state, _) = state();
        drop(state.update(Action::Open(target(1))));
        let generation = state.generation;
        state.cache_loading = true;
        drop(state.update(Action::Cached {
            generation,
            result: Ok(Some(Arc::new(cache::fixture()))),
        }));
        assert_eq!(state.selected, Some(path("src/main.rs")));
        assert_eq!(state.load, LoadState::Ready);
        assert!(state.context.is_none());
        assert_eq!(state.files[0].sync, ViewedSync::Unverified);
        drop(state.update(Action::ToggleViewed(path("src/main.rs"))));
        assert!(state.files[0].viewed);
        drop(state.update(Action::Loaded {
            generation,
            load: state.load_generation,
            result: Err("Offline".into()),
        }));
        assert_eq!(state.load, LoadState::Ready);
        assert!(state.context.is_none());
        let mut fresh = loaded(
            vec![entry("src/main.rs", ChangeKind::Modified)],
            vec![remote_file("src/main.rs", false)],
        );
        fresh.context.viewer = "other-account".into();
        state.adopt(&fresh);
        assert!(!state.files[0].viewed);
        assert_eq!(state.files[0].sync, ViewedSync::Settled);
        assert!(state.cached_viewer.is_none());
        assert_eq!(state.selected, Some(path("src/main.rs")));
        drop(state.update(Action::Cached {
            generation,
            result: Ok(Some(Arc::new(cache::fixture()))),
        }));
        assert!(
            !state.files[0].viewed,
            "late cache cannot replace fresh authority"
        );
    }

    #[test]
    fn cached_old_head_restores_only_selection_and_stale_load_cannot_open_another_target() {
        let (mut state, _) = state();
        let mut newer = target(1);
        Arc::make_mut(&mut newer.pull_request).head_ref_oid = "d".repeat(40);
        drop(state.open(newer));
        state.adopt_cache(cache::fixture());
        assert!(state.files.is_empty());
        assert!(state.range.is_none());
        state.adopt(&loaded(
            vec![entry("src/main.rs", ChangeKind::Modified)],
            vec![remote_file("src/main.rs", false)],
        ));
        assert_eq!(state.selected, Some(path("src/main.rs")));
        let generation = state.generation;
        drop(state.open(target(2)));
        drop(state.update(Action::Cached {
            generation,
            result: Ok(Some(Arc::new(cache::fixture()))),
        }));
        assert!(state.files.is_empty());
        assert!(state.selected.is_none());
    }

    #[test]
    fn cached_viewed_shortcut_does_not_advance_without_marking() {
        let (mut state, _) = state();
        drop(state.open(target(1)));
        let mut snapshot = cache::fixture();
        snapshot.files[0].viewed = false;
        snapshot.files.push(cache::File {
            entry: entry("z.rs", ChangeKind::Modified),
            viewed: false,
            unverified: false,
        });
        state.adopt_cache(snapshot);
        drop(state.update(Action::ToggleViewedAndAdvance));
        assert_eq!(state.selected, Some(path("src/main.rs")));
        assert!(!state.files[0].viewed);
    }

    #[test]
    fn multi_page_search_refresh_retains_loaded_depth_query_and_viewport() {
        use cosmic::iced::futures::StreamExt;
        let (mut state, api) = state();
        state.source = Some(ReviewSource {
            repository: target(1).repository,
            worktree: "/repo".into(),
        });
        state.browser_query = "needle".into();
        state.list = ListState::Ready(vec![listed(500)]);
        state.search = Some(RepositorySearch {
            query: "needle".into(),
            rows: (1..=100).map(listed).collect(),
            cursor: Some("page-3".into()),
        });
        state.list_request.last_refresh = Some(Instant::now());
        state.search_request.last_refresh = Some(Instant::now() - Duration::from_secs(31));
        state.browser_viewport.scroll_to(800.0);
        api.search_pages.lock().unwrap().extend([
            PullRequestPage {
                pull_requests: (2..=51).map(pull_request).collect(),
                next_cursor: Some("page-2".into()),
            },
            PullRequestPage {
                pull_requests: (52..=101).map(pull_request).collect(),
                next_cursor: Some("page-3".into()),
            },
        ]);
        let task = state.update(Action::RefreshIfDue(Instant::now()));
        let reply = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let mut stream = iced::runtime::task::into_stream(task).unwrap();
                while let Some(action) = stream.next().await {
                    if let iced::runtime::Action::Output(action @ Action::ListLoaded { .. }) =
                        action
                    {
                        return action;
                    }
                }
                panic!("list request produced no result");
            });
        drop(state.update(reply));
        assert_eq!(
            *api.searches.lock().unwrap(),
            vec![
                ("needle".into(), None),
                ("needle".into(), Some("page-2".into()))
            ]
        );
        let search = state.search.as_ref().expect("loaded search");
        assert_eq!(search.rows.len(), 100);
        assert!(state.listed_target(1).is_none());
        assert!(state.listed_target(101).is_some());
        assert!(
            matches!(&state.list, ListState::Ready(rows) if rows.len() == 1 && rows[0].pull_request.number == 500),
            "a search refresh leaves the open list alone"
        );
        assert_eq!(state.browser_query, "needle");
        assert_eq!(state.browser_viewport.offset(), 800.0);
    }

    #[test]
    fn visible_browser_refreshes_on_cadence_and_drops_closed_rows() {
        let (mut state, _) = state();
        drop(state.set_source(Some(ReviewSource {
            repository: target(1).repository,
            worktree: "/repo".into(),
        })));
        drop(state.update(Action::ListLoaded {
            generation: state.list_request.generation,
            result: Ok(PullRequestPage {
                pull_requests: vec![pull_request(1)],
                next_cursor: None,
            }),
        }));
        let before = state.browser_generation;
        drop(state.update(Action::RefreshIfDue(Instant::now())));
        assert_eq!(state.browser_generation, before);
        let due = state.list_request.last_refresh.unwrap() + Duration::from_secs(31);
        drop(state.update(Action::RefreshIfDue(due)));
        assert!(state.list_request.loading);
        assert!(state.listed_target(1).is_some());
        drop(state.update(Action::ListLoaded {
            generation: state.list_request.generation,
            result: Ok(PullRequestPage {
                pull_requests: vec![pull_request(2)],
                next_cursor: None,
            }),
        }));
        assert!(state.listed_target(1).is_none());
        assert!(state.listed_target(2).is_some());
    }

    #[test]
    fn selected_review_refresh_obeys_shared_server_and_transient_backoff() {
        for (host, error, manual_allowed) in [
            (
                "review-server-limit.invalid",
                crate::github::GitHubError::RateLimited {
                    limit: crate::github::polling::RateLimit::secondary(
                        crate::github::polling::now() + 120,
                    ),
                },
                false,
            ),
            (
                "review-transient-backoff.invalid",
                crate::github::GitHubError::Inspection("offline".into()),
                true,
            ),
        ] {
            let (mut state, _) = state();
            let mut selected = target(1);
            selected.repository = GitHubRepoKey::new(host, None, "o", "r").unwrap();
            state.target = Some(selected);
            state.load = LoadState::Ready;
            state.last_refresh = Some(Instant::now() - Duration::from_secs(31));
            let before = state.load_generation;
            crate::github::polling::failed(host, &error);

            drop(state.update(Action::RefreshIfDue(Instant::now())));
            assert_eq!(state.load_generation, before, "{host}");
            assert!(!state.refreshing, "{host}");
            assert_eq!(state.load, LoadState::Ready);

            drop(state.update(Action::Refresh));
            assert_eq!(
                state.load_generation,
                before + u64::from(manual_allowed),
                "{host}"
            );
            assert_eq!(state.refreshing, manual_allowed, "{host}");
            assert_eq!(state.load, LoadState::Ready);
            assert!(state.target.is_some());
            if !manual_allowed {
                assert!(state.notice.as_deref().unwrap().contains("Retrying at"));
            }

            // A UI completion has no credential authority. Only the service
            // that completed the request may clear its captured host budget;
            // a late callback must not alter another account's current budget.
            finish_load(&mut state, loaded(vec![], vec![]));
            assert!(!crate::github::polling::ready(host, false));
            assert!(!state.refreshing);
        }
    }

    /// Coming back to the window reads a review that went stale meanwhile
    /// at once, through the same pacing as the cadence, instead of leaving
    /// it to the next tick or a button. A fresh one, or a host GitHub has
    /// paused, is left alone.
    #[test]
    fn returning_to_a_stale_review_reads_it_through_the_shared_pacing() {
        let host = "review-focus-return.invalid";
        let (mut state, _) = state();
        let mut selected = target(1);
        selected.repository = GitHubRepoKey::new(host, None, "o", "r").unwrap();
        state.target = Some(selected);
        state.load = LoadState::Ready;
        state.force_conversation = false;

        state.last_refresh = Some(Instant::now() - Duration::from_secs(10));
        let before = state.load_generation;
        drop(state.update(Action::BrowserFocused));
        assert_eq!(state.load_generation, before, "a fresh review is not read");
        assert!(!state.refreshing);

        state.last_refresh = Some(Instant::now() - REVIEW_REFRESH_INTERVAL);
        drop(state.update(Action::BrowserFocused));
        assert_eq!(state.load_generation, before + 1, "a stale one is");
        assert!(state.refreshing);
        assert!(
            !state.force_conversation,
            "the read is the cadence's, not a manual one"
        );
        drop(state.update(Action::BrowserFocused));
        assert_eq!(state.load_generation, before + 1, "one read at a time");
        finish_load(&mut state, loaded(vec![], vec![]));

        state.last_refresh = Some(Instant::now() - REVIEW_REFRESH_INTERVAL);
        crate::github::polling::failed(
            host,
            &crate::github::GitHubError::Inspection("offline".into()),
        );
        drop(state.update(Action::BrowserFocused));
        assert_eq!(
            state.load_generation,
            before + 1,
            "a host in backoff waits for its pacing"
        );
        assert!(!state.refreshing);
    }

    /// The review and the browser keep themselves current, so neither has a
    /// control for reading them again; a list that fails offers Try again.
    #[test]
    fn neither_the_review_nor_the_browser_offers_a_refresh() {
        use crate::ui_controls::accessibility_probe::control_bounds;
        fn names(element: Element<'_, Action>) -> Vec<String> {
            control_bounds(element, 900.0)
                .into_iter()
                .map(|(name, _)| name)
                .collect()
        }
        let (mut state, _) = state();
        drop(state.set_source(Some(ReviewSource {
            repository: target(1).repository,
            worktree: "/repo".into(),
        })));
        drop(state.update(Action::ListLoaded {
            generation: state.list_request.generation,
            result: Ok(PullRequestPage {
                pull_requests: vec![pull_request(1)],
                next_cursor: None,
            }),
        }));
        let browser = names(state.browser(false));
        assert!(
            !browser.iter().any(|name| name.contains("efresh")),
            "{browser:?}"
        );
        assert!(
            !browser.iter().any(|name| name == "Try again"),
            "{browser:?}"
        );

        // A later read fails: the rows stay, with the reason and Try again.
        drop(state.update(Action::LoadList));
        drop(state.update(Action::ListLoaded {
            generation: state.list_request.generation,
            result: Err("GitHub is unreachable.".into()),
        }));
        assert!(state.listed_target(1).is_some());
        assert!(
            browser_texts(&state)
                .iter()
                .any(|text| text == "GitHub is unreachable.")
        );
        let browser = names(state.browser(false));
        assert!(
            browser.iter().any(|name| name == "Try again"),
            "{browser:?}"
        );

        state.target = Some(target(1));
        state.load = LoadState::Ready;
        let header = names(state.header(false, false));
        assert!(
            header.iter().any(|name| name == "Open on GitHub"),
            "{header:?}"
        );
        assert!(
            !header.iter().any(|name| name.contains("efresh")),
            "{header:?}"
        );
    }

    /// What pressing the control named `name` in `element`, laid out 900
    /// wide, asks for; nothing when there is no such control or it is off.
    fn press_named<'a>(
        element: impl Fn() -> Element<'a, Action>,
        name: &str,
    ) -> Option<Vec<Action>> {
        use crate::ui_controls::accessibility_probe::{control_bounds, headless_renderer};
        use cosmic::iced::advanced::{clipboard, mouse};
        use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
        use cosmic::iced::{Event, Size};
        let (_, bounds) = control_bounds(element(), 900.0)
            .into_iter()
            .find(|(control, _)| control == name)?;
        let at = bounds.center();
        let mut renderer = headless_renderer();
        let mut ui = UserInterface::build(
            element(),
            Size::new(900.0, 2000.0),
            Cache::default(),
            &mut renderer,
        );
        let mut messages = Vec::new();
        let _ = ui.update(
            &[
                Event::Mouse(mouse::Event::CursorMoved { position: at }),
                Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
                Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
            ],
            mouse::Cursor::Available(at),
            &mut renderer,
            &mut clipboard::Null,
            &mut messages,
        );
        Some(messages)
    }

    /// Every read that fails says why and offers Try again that repeats
    /// that read, except while GitHub's pacing holds reads, which resume on
    /// their own; a review read again successfully drops the failure.
    #[test]
    fn each_read_failure_offers_try_again_for_that_read() {
        let browser_source = |host: &str| ReviewSource {
            repository: GitHubRepoKey::new(host, None, "o", "r").unwrap(),
            worktree: "/repo".into(),
        };

        // Opening by number retries the open, not the list.
        let (mut state, _) = state();
        drop(state.set_source(Some(browser_source("open-number-retry.invalid"))));
        crate::pull_request_review::test_support::ready_due_browser(&mut state);
        drop(state.update(Action::OpenNumber(7)));
        drop(state.update(Action::TargetLoaded {
            generation: state.generation,
            number: 7,
            result: Err("Not found.".into()),
        }));
        assert!(state.list_request.error.is_none());
        assert!(
            browser_texts(&state)
                .iter()
                .any(|text| text == "Couldn’t open #7. Not found.")
        );
        let pressed = press_named(|| state.browser(false), "Try again").unwrap();
        assert!(
            matches!(
                pressed.as_slice(),
                [Action::BrowserFenced { action, .. }] if matches!(**action, Action::OpenNumber(7))
            ),
            "{pressed:?}"
        );
        // It belongs to the number asked for, not to the next search.
        drop(state.update(Action::BrowserQuery("login".into())));
        assert!(state.open_error.is_none());

        // Try again repeats only the read that failed.
        state.search_request.cancel();
        state.search_request.error = Some("Search failed.".into());
        let (listed, searched) = (
            state.list_request.generation,
            state.search_request.generation,
        );
        drop(state.update(Action::RetryBrowser));
        assert_eq!(state.list_request.generation, listed, "the list stood");
        assert_ne!(state.search_request.generation, searched, "the search ran");

        // Paused by GitHub's limit, the reason shows without Try again.
        let source = browser_source("browser-paused-retry.invalid");
        let (mut state, _) = self::state();
        drop(state.set_source(Some(source.clone())));
        crate::pull_request_review::test_support::ready_due_browser(&mut state);
        crate::github::polling::failed(
            &source.repository.authority(),
            &crate::github::GitHubError::RateLimited {
                limit: crate::github::polling::RateLimit::secondary(
                    crate::github::polling::now() + 120,
                ),
            },
        );
        drop(state.update(Action::LoadList));
        assert!(state.list_request.error.is_some());
        assert!(press_named(|| state.browser(false), "Try again").is_none());
        let (mut unopened, _) = self::state();
        drop(unopened.set_source(Some(source)));
        assert!(matches!(unopened.list, ListState::Failed(_)));
        assert!(press_named(|| unopened.browser(false), "Try again").is_none());

        // A loaded review whose next read fails keeps what it showed and
        // offers Try again, until a read succeeds.
        let (mut state, _) = self::state();
        let mut selected = target(1);
        selected.repository =
            GitHubRepoKey::new("review-read-retry.invalid", None, "o", "r").unwrap();
        state.target = Some(selected);
        state.load = LoadState::Ready;
        state.force_conversation = false;
        state.last_refresh = Some(Instant::now() - REVIEW_REFRESH_INTERVAL);
        drop(state.update(Action::RefreshIfDue(Instant::now())));
        assert!(state.refreshing);
        drop(state.update(Action::Loaded {
            generation: state.generation,
            load: state.load_generation,
            result: Err("GitHub is unreachable.".into()),
        }));
        assert_eq!(state.load, LoadState::Ready);
        let texts = element_texts(state.notice(false));
        assert!(
            texts
                .iter()
                .any(|text| text.contains("GitHub is unreachable.")),
            "{texts:?}"
        );
        let pressed = press_named(|| state.notice(false), "Try again").unwrap();
        assert!(
            matches!(pressed.as_slice(), [Action::Refresh]),
            "{pressed:?}"
        );
        // A rate limit holds the retry too, so it isn't offered meanwhile.
        // The limit is scoped to this check, so the read below still runs.
        let host = state.target.as_ref().unwrap().repository.authority();
        crate::github::polling::with_scope("review-read-retry-limited", || {
            crate::github::polling::failed(
                &host,
                &crate::github::GitHubError::RateLimited {
                    limit: crate::github::polling::RateLimit::secondary(
                        crate::github::polling::now() + 120,
                    ),
                },
            );
            assert!(press_named(|| state.notice(false), "Try again").is_none());
        });
        let load = state.load_generation;
        drop(state.update(Action::Refresh));
        assert_eq!(
            state.load_generation,
            load + 1,
            "Try again reads the review"
        );
        finish_load(&mut state, loaded(Vec::new(), Vec::new()));
        assert!(state.read_error.is_none());
        assert!(element_texts(state.notice(false)).is_empty());
    }

    #[test]
    fn blocked_repository_search_keeps_rows_and_reports_its_pending_query() {
        let (mut state, _) = state();
        let repository =
            GitHubRepoKey::new("browser-server-limit.invalid", None, "o", "r").unwrap();
        state.source = Some(ReviewSource {
            repository: repository.clone(),
            worktree: "/repo".into(),
        });
        state.list = ListState::Ready(vec![listed(1)]);
        let before = state.browser_generation;
        crate::github::polling::failed(
            &repository.authority(),
            &crate::github::GitHubError::RateLimited {
                limit: crate::github::polling::RateLimit::secondary(
                    crate::github::polling::now() + 120,
                ),
            },
        );

        drop(state.update(Action::BrowserQuery("needle".into())));
        drop(state.update(Action::BrowserSearch("needle".into())));
        assert_eq!(state.browser_generation, before);
        assert!(!state.search_request.loading);
        assert!(
            matches!(&state.list, ListState::Ready(rows) if rows.len() == 1 && rows[0].pull_request.number == 1)
        );
        assert!(state.search.is_none());
        assert_eq!(
            state.browser_query_status(),
            " · repository search unavailable"
        );
        assert!(
            state
                .search_request
                .error
                .as_deref()
                .unwrap()
                .contains("Retrying at")
        );
        assert!(
            state.list_request.error.is_none(),
            "the open list was not asked for anything"
        );

        // The same budget must give an unopened browser a truthful error,
        // rather than a spinner for a request it did not start.
        let (mut unopened, _) = self::state();
        drop(unopened.set_source(state.source.clone()));
        assert!(!unopened.list_request.loading);
        assert!(
            matches!(&unopened.list, ListState::Failed(message) if message.contains("Retrying at"))
        );
    }

    #[test]
    fn repository_search_ignores_obsolete_query_and_old_page() {
        let (mut state, _) = state();
        drop(state.set_source(Some(ReviewSource {
            repository: target(1).repository,
            worktree: "/repo".into(),
        })));
        let open = state.list_request.generation;
        drop(state.update(Action::BrowserQuery("old query".into())));
        drop(state.update(Action::BrowserSearch("old query".into())));
        let old_search = state.search_request.generation;
        assert!(
            state.list_request.answers(open),
            "a search never interrupts the open list's first load"
        );
        drop(state.update(Action::BrowserQuery("needle".into())));
        assert!(
            !state.search_request.loading,
            "a changed query cancels the old search"
        );
        drop(state.update(Action::BrowserSearch("old query".into())));
        assert!(
            !state.search_request.loading,
            "an obsolete debounce starts nothing"
        );
        drop(state.update(Action::ListLoaded {
            generation: old_search,
            result: Ok(PullRequestPage {
                pull_requests: vec![pull_request(1)],
                next_cursor: None,
            }),
        }));
        assert!(state.listed_target(1).is_none());
        assert!(state.search.is_none());
        drop(state.update(Action::BrowserSearch("needle".into())));
        assert!(state.search_request.loading);
        drop(state.update(Action::ListLoaded {
            generation: state.search_request.generation,
            result: Ok(PullRequestPage {
                pull_requests: vec![pull_request(2)],
                next_cursor: None,
            }),
        }));
        assert_eq!(state.search.as_ref().unwrap().query, "needle");
        assert!(state.listed_target(2).is_some());
        assert_eq!(state.list, ListState::Loading, "the open list is still due");
        drop(state.update(Action::ListLoaded {
            generation: open,
            result: Ok(PullRequestPage {
                pull_requests: vec![pull_request(3)],
                next_cursor: None,
            }),
        }));
        assert!(state.listed_target(3).is_some());
    }

    #[test]
    fn a_failed_search_typed_during_the_first_load_leaves_the_list_loading_truthfully() {
        let (mut state, _) = state();
        drop(state.set_source(Some(ReviewSource {
            repository: target(1).repository,
            worktree: "/repo".into(),
        })));
        let open = state.list_request.generation;
        drop(state.update(Action::BrowserQuery("needle".into())));
        drop(state.update(Action::BrowserSearch("needle".into())));
        drop(state.update(Action::ListLoaded {
            generation: state.search_request.generation,
            result: Err("offline".into()),
        }));
        assert!(
            state.list_request.answers(open),
            "the open list is still in flight"
        );
        assert!(state.list_request.error.is_none());
        assert_eq!(
            state.browser_query_status(),
            " · repository search unavailable"
        );
        drop(state.update(Action::ListLoaded {
            generation: open,
            result: Err("offline".into()),
        }));
        assert_eq!(state.list, ListState::Failed("offline".into()));
        // A new query forgets the old search's error.
        drop(state.update(Action::BrowserQuery("other".into())));
        assert!(state.search_request.error.is_none());
        assert_eq!(state.browser_query_status(), " · searching repository…");
    }

    #[test]
    fn cadence_refreshes_open_list_behind_an_active_search() {
        let (mut state, _) = state();
        drop(state.set_source(Some(ReviewSource {
            repository: target(1).repository,
            worktree: "/repo".into(),
        })));
        let titled = |number, title: &str| {
            let mut pull_request = pull_request(number);
            pull_request.title = title.into();
            pull_request
        };
        drop(state.update(Action::ListLoaded {
            generation: state.list_request.generation,
            result: Ok(PullRequestPage {
                pull_requests: vec![titled(2, "Flux sensor"), titled(1, "Flux capacitor")],
                next_cursor: None,
            }),
        }));
        drop(state.update(Action::BrowserQuery("flux".into())));
        drop(state.update(Action::BrowserSearch("flux".into())));
        drop(state.update(Action::ListLoaded {
            generation: state.search_request.generation,
            result: Ok(PullRequestPage {
                pull_requests: vec![titled(2, "Flux sensor"), titled(1, "Flux capacitor")],
                next_cursor: None,
            }),
        }));
        let due = Instant::now() + Duration::from_secs(31);
        drop(state.update(Action::RefreshIfDue(due)));
        assert!(state.list_request.loading, "the open list refreshes too");
        assert!(state.search_request.loading);
        // #1 closed: neither list may keep showing it.
        let still_open = || PullRequestPage {
            pull_requests: vec![titled(2, "Flux sensor")],
            next_cursor: None,
        };
        drop(state.update(Action::ListLoaded {
            generation: state.list_request.generation,
            result: Ok(still_open()),
        }));
        drop(state.update(Action::ListLoaded {
            generation: state.search_request.generation,
            result: Ok(still_open()),
        }));
        let visible: Vec<_> = state
            .browser_matches()
            .iter()
            .map(|row| row.pull_request.number)
            .collect();
        assert_eq!(visible, vec![2]);
    }

    /// The text the pull request browser shows, as rendered.
    fn browser_texts(state: &State) -> Vec<String> {
        element_texts(state.browser(false))
    }

    fn element_texts(mut element: Element<'_, Action>) -> Vec<String> {
        use cosmic::iced::advanced::{
            Layout, layout,
            widget::{Operation, Tree},
        };
        #[derive(Default)]
        struct Texts(Vec<String>);
        impl Operation for Texts {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                visit(self);
            }
            fn text(&mut self, _: Option<&widget::Id>, _: iced::Rectangle, text: &str) {
                self.0.push(text.to_owned());
            }
        }
        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let mut tree = Tree::new(element.as_widget());
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(iced::Size::ZERO, iced::Size::new(900.0, 900.0)),
        );
        let mut texts = Texts::default();
        element
            .as_widget_mut()
            .operate(&mut tree, Layout::new(&node), &renderer, &mut texts);
        texts.0
    }

    /// A device too old to answer a review tells the pane so, in those
    /// words, rather than as a gh that isn't installed.
    #[test]
    fn an_older_device_tells_the_pane_to_update_it() {
        use cosmic::iced::futures::StreamExt;

        // How a daemon from before reviews answers one of its requests.
        let device = Arc::new(cagents_source_control::DeviceReview::with_transport(
            "/srv/demo".into(),
            Some("studio".into()),
            Arc::new(|_| {
                Err(format!(
                    "{}: unknown variant `Review`",
                    cagents_source_control::UNREADABLE_REQUEST
                ))
            }),
        ));
        let host = "review-older-device-test.invalid";
        let mut state = State::with_git(device.clone(), device);
        let mut target = target(1);
        target.repository = GitHubRepoKey::new(host, None, "o", "r").unwrap();
        let mut stream = iced::runtime::task::into_stream(state.open(target)).unwrap();
        // Read the pane only once the review has failed: its renderer
        // starts a runtime of its own.
        let actions = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let mut actions = Vec::new();
                while let Some(action) = stream.next().await {
                    if let iced::runtime::Action::Output(action) = action {
                        actions.push(action);
                    }
                }
                actions
            });
        for action in actions {
            drop(state.update_inner(action));
        }
        let update = "studio has an older cagents. Update studio to review pull requests here.";
        assert_eq!(state.load, LoadState::Failed(update.to_owned()));
        let texts = element_texts(state.notice(false));
        assert!(
            texts.contains(&format!("Couldn’t load this pull request. {update}")),
            "{texts:?}"
        );
        assert!(
            texts
                .iter()
                .all(|text| !text.contains("GitHub CLI") && !text.contains("gh:")),
            "{texts:?}"
        );
    }

    /// Pull requests in project, on a device too old to list them, says to
    /// update the device rather than that gh failed.
    #[test]
    fn an_older_device_tells_the_list_to_update_it() {
        use cosmic::iced::futures::StreamExt;

        let device = Arc::new(cagents_source_control::DeviceReview::with_transport(
            "/srv/demo".into(),
            Some("studio".into()),
            Arc::new(|_| {
                Err(format!(
                    "{}: unknown variant `Review`",
                    cagents_source_control::UNREADABLE_REQUEST
                ))
            }),
        ));
        let mut state = State::with_git(device.clone(), device);
        let task = state.set_source(Some(ReviewSource {
            repository: GitHubRepoKey::new("review-older-list-test.invalid", None, "o", "r")
                .unwrap(),
            worktree: "/srv/demo".into(),
        }));
        let mut stream = iced::runtime::task::into_stream(task).unwrap();
        let actions = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let mut actions = Vec::new();
                while let Some(action) = stream.next().await {
                    if let iced::runtime::Action::Output(action) = action {
                        actions.push(action);
                    }
                }
                actions
            });
        for action in actions {
            drop(state.update_inner(action));
        }
        let update = "studio has an older cagents. Update studio to review pull requests here.";
        let texts = browser_texts(&state);
        assert!(
            texts.contains(&format!("Couldn’t list pull requests. {update}")),
            "{texts:?}"
        );
        assert!(
            texts
                .iter()
                .all(|text| !text.contains("GitHub CLI") && !text.contains("gh:")),
            "{texts:?}"
        );
    }

    /// Runs `task` to its end and hands the pane what it answered.
    fn settle(state: &mut State, task: ActionTask) {
        use cosmic::iced::futures::StreamExt;

        let Some(mut stream) = iced::runtime::task::into_stream(task) else {
            return;
        };
        let actions = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let mut actions = Vec::new();
                while let Some(action) = stream.next().await {
                    if let iced::runtime::Action::Output(action) = action {
                        actions.push(action);
                    }
                }
                actions
            });
        for action in actions {
            drop(state.update_inner(action));
        }
    }

    /// A rate limit a device's gh meets pauses that device window's pull
    /// requests until it resets: polling and Try again stop asking the
    /// device and show when it resets, while this computer's budget for the
    /// host stays open.
    #[test]
    fn a_devices_rate_limit_pauses_its_pull_requests() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let host = "review-device-rate-limit-test.invalid";
        let reset = crate::github::polling::now() + 600;
        let asked = Arc::new(AtomicUsize::new(0));
        let device = Arc::new(cagents_source_control::DeviceReview::with_transport(
            "/srv/demo".into(),
            Some("rate-limited-pane-studio".into()),
            Arc::new({
                let asked = asked.clone();
                move |_| {
                    asked.fetch_add(1, Ordering::SeqCst);
                    Ok(crate::repository::RepositoryReply::Review(Err(
                        crate::repository::ReviewFailure::RateLimited(
                            crate::github::polling::RateLimit::primary("graphql", reset),
                        ),
                    )))
                }
            }),
        ));
        let mut state = State::with_git(device.clone(), device);
        let task = state.set_source(Some(ReviewSource {
            repository: GitHubRepoKey::new(host, None, "o", "r").unwrap(),
            worktree: "/srv/demo".into(),
        }));
        settle(&mut state, task);
        assert_eq!(asked.load(Ordering::SeqCst), 1);
        let limit = crate::github::polling::RateLimit::primary("graphql", reset).to_string();

        let task = state.update(Action::RefreshIfDue(
            Instant::now() + Duration::from_secs(600),
        ));
        settle(&mut state, task);
        let task = state.update(Action::LoadList);
        settle(&mut state, task);
        assert_eq!(
            asked.load(Ordering::SeqCst),
            1,
            "the device isn't asked again"
        );
        assert!(state.list_request.error.is_none());
        let texts = browser_texts(&state);
        assert_eq!(
            texts.iter().filter(|text| text.contains(&limit)).count(),
            1,
            "{texts:?}"
        );
        assert!(crate::github::polling::ready(host, false));
    }

    #[test]
    fn a_devices_rate_limit_replaces_the_selected_review_load_error_on_retry() {
        use crate::repository::{
            RepositoryReply, RepositoryRequest, ReviewFailure, ReviewOperation,
        };
        use std::sync::atomic::{AtomicUsize, Ordering};

        let reset = crate::github::polling::now() + 600;
        let limit = crate::github::polling::RateLimit::primary("graphql", reset);
        let load_error = "The device checkout is unavailable";
        let asked = Arc::new(AtomicUsize::new(0));
        let device = Arc::new(cagents_source_control::DeviceReview::with_transport(
            "/repo".into(),
            Some("rate-limited-selected-review".into()),
            Arc::new({
                let asked = asked.clone();
                let limit = limit.clone();
                move |request| {
                    asked.fetch_add(1, Ordering::SeqCst);
                    let RepositoryRequest::Review { operation, .. } = request else {
                        panic!("expected a review request");
                    };
                    let failure = match operation {
                        ReviewOperation::Refresh(_) => ReviewFailure::Failed(load_error.into()),
                        ReviewOperation::Context(_) => ReviewFailure::RateLimited(limit.clone()),
                        other => panic!("unexpected review operation {other:?}"),
                    };
                    Ok(RepositoryReply::Review(Err(failure)))
                }
            }),
        ));
        let mut target = target(1);
        target.repository =
            GitHubRepoKey::new("selected-review-cooldown.invalid", None, "o", "r").unwrap();
        let key = PullRequestKey::new(target.repository.clone(), 2).unwrap();
        let mut state = State::with_git(device.clone(), device.clone());
        let task = state.open(target);
        settle(&mut state, task);
        assert_eq!(state.load, LoadState::Failed(load_error.into()));

        assert!(matches!(
            device.review_context(&key, &CancellationToken::new()),
            Err(crate::github::GitHubError::RateLimited { .. })
        ));
        let task = state.update(Action::Refresh);
        settle(&mut state, task);
        let texts = element_texts(state.notice(false));
        assert!(
            texts.contains(&format!("Couldn’t load this pull request. {limit}")),
            "{texts:?}"
        );
        assert_eq!(asked.load(Ordering::SeqCst), 2);
    }

    /// A pane whose repository nothing watches for review requests, as in a
    /// device window, doesn't say it is checking for them.
    #[test]
    fn an_untracked_pane_does_not_wait_for_review_requests() {
        let (mut state, _) = state();
        state.source = Some(ReviewSource {
            repository: target(1).repository,
            worktree: "/repo".into(),
        });
        let checking = "Checking review requests…".to_owned();
        let texts = browser_texts(&state);
        assert!(texts.contains(&checking), "{texts:?}");
        state.set_review_requests_tracked(false);
        let texts = browser_texts(&state);
        assert!(!texts.contains(&checking), "{texts:?}");
        state.set_review_requests_tracked(true);
        let texts = browser_texts(&state);
        assert!(texts.contains(&checking), "{texts:?}");
    }

    #[test]
    fn request_only_rows_count_toward_the_matching_caption() {
        use crate::github::review_requests::{
            Current, Entry,
            scan::{History, Requested},
        };

        let (mut state, _) = state();
        let key = target(1).repository;
        state.source = Some(ReviewSource {
            repository: key.clone(),
            worktree: "/repo".into(),
        });
        state.list = ListState::Ready(vec![listed(1)]);
        let requested = [(3, History::ReRequested), (2, History::First)]
            .into_iter()
            .map(|(number, history)| {
                let current = Current {
                    id: format!("request-{number}"),
                    as_code_owner: false,
                    requested_reviewer: None,
                };
                (
                    number,
                    Requested {
                        entry: Entry {
                            number,
                            title: format!("Requested change {number}"),
                            url: format!("https://github.com/o/r/pull/{number}")
                                .parse()
                                .unwrap(),
                            viewer_latest_review_request: Some(current.clone()),
                        },
                        current,
                        history,
                    },
                )
            })
            .collect();
        state.sync_review_requests([(
            &key,
            &Arc::new(request_ui::Snapshot {
                viewer: None,
                requested,
                error: None,
            }),
        )]);

        state.browser_filter = BrowserFilter::NeedsReview;
        assert!(state.browser_matches().is_empty());
        assert_eq!(state.request_only_rows().len(), 2);
        // The caption the reader sees counts the two request rows it shows.
        assert!(
            browser_texts(&state).contains(&"2 matching · 1 loaded".to_owned()),
            "{:?}",
            browser_texts(&state)
        );
        assert_eq!(
            state
                .request_only_rows()
                .iter()
                .map(|request| request.entry.number)
                .collect::<Vec<_>>(),
            vec![2, 3]
        );

        state.browser_filter = BrowserFilter::ReRequested;
        assert_eq!(state.request_only_rows().len(), 1);
        assert_eq!(state.request_only_rows()[0].entry.number, 3);
        state.browser_query = "no matching request".into();
        assert_eq!(state.request_only_rows().len(), 0);

        state.browser_filter = BrowserFilter::NeedsReview;
        assert_eq!(state.request_only_rows().len(), 0);
        state.browser_query = "  REQUESTED CHANGE 2  ".into();
        assert_eq!(state.request_only_rows().len(), 1);
        assert_eq!(state.request_only_rows()[0].entry.number, 2);
        state.browser_query = " #3 ".into();
        assert_eq!(state.request_only_rows().len(), 1);
        assert_eq!(state.request_only_rows()[0].entry.number, 3);

        state.browser_query.clear();
        state.list = ListState::Ready(vec![listed(1), listed(2)]);
        assert_eq!(state.request_only_rows().len(), 1);
        assert_eq!(state.request_only_rows()[0].entry.number, 3);
        assert_eq!(state.browser_matches().len(), 1);

        state.browser_filter = BrowserFilter::All;
        assert!(state.request_only_rows().is_empty());
    }

    #[test]
    fn repository_search_adds_to_local_matches_and_clearing_keeps_loaded_depth() {
        let (mut state, _) = state();
        drop(state.set_source(Some(ReviewSource {
            repository: target(1).repository,
            worktree: "/repo".into(),
        })));
        let titled = |number, title: &str| {
            let mut pull_request = pull_request(number);
            pull_request.title = title.into();
            pull_request
        };
        drop(
            state.update(Action::ListLoaded {
                generation: state.list_request.generation,
                result: Ok(PullRequestPage {
                    pull_requests: (51..=150)
                        .rev()
                        .map(|number| titled(number, "Routine change"))
                        .chain([titled(50, "Calibrate capacitor")])
                        .collect(),
                    next_cursor: Some("page-3".into()),
                }),
            }),
        );
        // GitHub matches whole words, so a partial word finds nothing remotely;
        // the loaded match must not disappear when that answer arrives.
        let visible = |state: &State| {
            state
                .browser_matches()
                .iter()
                .map(|row| row.pull_request.number)
                .collect::<Vec<_>>()
        };
        drop(state.update(Action::BrowserQuery("capac".into())));
        assert_eq!(
            visible(&state),
            vec![50],
            "loaded matches show while typing"
        );
        drop(state.update(Action::BrowserSearch("capac".into())));
        assert_eq!(state.search_request.query, "capac");
        drop(state.update(Action::ListLoaded {
            generation: state.search_request.generation,
            result: Ok(PullRequestPage {
                pull_requests: Vec::new(),
                next_cursor: None,
            }),
        }));
        assert_eq!(visible(&state), vec![50]);
        assert_eq!(state.browser_query_status(), " · repository searched");
        // A server match whose title lacks the literal text is still shown.
        drop(state.update(Action::BrowserQuery("calibrate".into())));
        drop(state.update(Action::BrowserSearch("calibrate".into())));
        drop(state.update(Action::ListLoaded {
            generation: state.search_request.generation,
            result: Ok(PullRequestPage {
                pull_requests: vec![titled(7, "Calibrating sensors")],
                next_cursor: None,
            }),
        }));
        assert_eq!(
            visible(&state),
            vec![50, 7],
            "newest first, as in the open list"
        );
        assert!(state.listed_target(7).is_some());
        // Clearing returns to the open list at its depth, without a reload.
        let generation = state.browser_generation;
        drop(state.update(Action::BrowserQuery(String::new())));
        drop(state.update(Action::BrowserSearch(String::new())));
        assert_eq!(state.browser_generation, generation);
        assert!(!state.list_request.loading);
        assert!(matches!(&state.list, ListState::Ready(rows) if rows.len() == 101));
        assert_eq!(state.list_cursor.as_deref(), Some("page-3"));
        assert_eq!(visible(&state).len(), 101);
        assert!(state.listed_target(7).is_none());
        // Whitespace does not restart a search or move the viewport.
        state.browser_viewport.scroll_to(300.0);
        drop(state.update(Action::BrowserQuery("  ".into())));
        assert_eq!(state.browser_viewport.offset(), 300.0);
    }

    #[test]
    fn browser_pages_are_lazy_deduplicated_and_retryable() {
        let (mut state, _) = state();
        drop(state.set_source(Some(ReviewSource {
            repository: target(1).repository,
            worktree: "/repo".into(),
        })));
        drop(state.update(Action::ListLoaded {
            generation: state.list_request.generation,
            result: Ok(PullRequestPage {
                pull_requests: vec![pull_request(1)],
                next_cursor: Some("page-2".into()),
            }),
        }));
        assert!(!state.list_request.loading);
        assert!(state.listed_target(1).is_some());
        drop(state.update(Action::LoadMore));
        let page_generation = state.browser_generation;
        drop(state.update(Action::LoadMore));
        assert_eq!(
            state.browser_generation, page_generation,
            "one page at a time"
        );
        drop(state.update(Action::ListLoaded {
            generation: page_generation,
            result: Err("offline".into()),
        }));
        assert!(
            state.listed_target(1).is_some(),
            "failed next page retains loaded rows"
        );
        assert_eq!(state.list_cursor.as_deref(), Some("page-2"));
        drop(state.update(Action::LoadMore));
        drop(state.update(Action::ListLoaded {
            generation: state.list_request.generation,
            result: Ok(PullRequestPage {
                pull_requests: vec![pull_request(1), pull_request(2)],
                next_cursor: None,
            }),
        }));
        let ListState::Ready(rows) = &state.list else {
            panic!("missing rows");
        };
        assert_eq!(
            rows.iter()
                .map(|row| row.pull_request.number)
                .collect::<Vec<_>>(),
            vec![1, 2]
        );
        assert!(state.list_request.error.is_none());
        let completed = state.browser_generation;
        drop(state.update(Action::LoadMore));
        assert_eq!(state.browser_generation, completed);
    }

    #[test]
    fn browser_append_renews_only_rows_the_page_returned() {
        for search in [false, true] {
            let (mut state, _) = state();
            drop(state.set_source(Some(ReviewSource {
                repository: target(1).repository,
                worktree: "/repo".into(),
            })));
            if search {
                drop(state.update(Action::BrowserQuery("needle".into())));
                drop(state.update(Action::BrowserSearch("needle".into())));
            }
            let complete = |state: &mut State, read_at, result| {
                let request = if search {
                    &mut state.search_request
                } else {
                    &mut state.list_request
                };
                request.started_at = read_at;
                let generation = request.generation;
                drop(state.update(Action::ListLoaded { generation, result }));
            };
            let first = browser_unix_ms();
            let next = first + 1_000;
            complete(
                &mut state,
                first,
                Ok(PullRequestPage {
                    pull_requests: vec![pull_request(1), pull_request(2)],
                    next_cursor: Some("page-2".into()),
                }),
            );
            drop(state.update(Action::LoadMore));
            complete(&mut state, next, Err("offline".into()));
            drop(state.update(Action::LoadMore));
            let mut reread = pull_request(2);
            reread.title = "Updated title".into();
            complete(
                &mut state,
                next,
                Ok(PullRequestPage {
                    pull_requests: vec![reread, pull_request(3)],
                    next_cursor: None,
                }),
            );

            use WorktreePullRequestState::Open;
            let first_lapse = Open.holds_until(Some(first));
            assert_eq!(
                state.browser_lapse.as_ref().map(|(at, _)| *at),
                Some(first_lapse)
            );
            drop(state.update(Action::BrowserLapsed(first_lapse)));
            let rows = if search {
                &state.current_search().unwrap().rows
            } else {
                let ListState::Ready(rows) = &state.list else {
                    panic!("expected open pull requests");
                };
                rows
            };
            assert_eq!(
                rows.iter()
                    .map(|row| (row.pull_request.number, row.read_at))
                    .collect::<Vec<_>>(),
                vec![(1, first), (2, next), (3, next)]
            );
            assert_eq!(rows[1].pull_request.title, "Updated title");
            let shown = |row: &ListedPullRequest| {
                Holds::at(state.browser_held_at, Some(row.read_at)).shows(Open)
            };
            assert!(!shown(&rows[0]));
            assert!(shown(&rows[1]));
            assert!(state.listed_target(1).is_some());
            assert_eq!(
                state.browser_lapse.as_ref().map(|(at, _)| *at),
                Some(Open.holds_until(Some(next)))
            );
        }
    }

    #[test]
    fn browser_search_prefers_its_newer_duplicate_with_its_own_evidence() {
        let (mut state, _) = state();
        drop(state.set_source(Some(ReviewSource {
            repository: target(1).repository,
            worktree: "/repo".into(),
        })));
        let mut old = pull_request(1);
        old.title = "Needle".into();
        state.list = ListState::Ready(vec![ListedPullRequest::new(old, 1_000)]);
        state.browser_query = "needle".into();
        let fresh = ListedPullRequest::new(pull_request(1), 2_000);
        state.search = Some(RepositorySearch {
            query: "needle".into(),
            rows: vec![fresh.clone()],
            cursor: None,
        });
        assert_eq!(state.browser_matches(), vec![&fresh]);
        assert_eq!(
            state.listed_target(1).unwrap().pull_request,
            fresh.pull_request
        );

        state.browser_query.clear();
        assert_eq!(state.browser_matches()[0].read_at, 1_000);
        assert_eq!(state.listed_target(1).unwrap().pull_request.title, "Needle");
    }

    #[test]
    fn browser_search_keeps_the_newer_lifecycle_visible_and_selectable() {
        let (mut state, _) = state();
        let mut open = pull_request(1);
        open.title = "Renamed change".into();
        open.updated_at = "2026-01-02T00:00:00Z".into();
        let open = ListedPullRequest::new(open, 1_000);
        state.list = ListState::Ready(vec![open.clone()]);
        state.browser_query = "needle".into();
        state.search = Some(RepositorySearch {
            query: "needle".into(),
            rows: vec![ListedPullRequest::new(pull_request(1), 2_000)],
            cursor: None,
        });

        assert_eq!(state.browser_matches(), vec![&open]);
        assert_eq!(state.listed_pull_request(1), Some(&open.pull_request));
    }

    #[tokio::test]
    async fn browser_deadline_wakes_without_another_github_read() {
        use crate::ui_controls::OPEN_HOLDS_FOR_MS;
        use cosmic::iced::futures::StreamExt;

        let (mut state, _) = state();
        let deadline = browser_unix_ms() - 1_000;
        state.list = ListState::Ready(vec![ListedPullRequest::new(
            pull_request(1),
            deadline - OPEN_HOLDS_FOR_MS,
        )]);
        let wake = state.hold_browser_pull_requests(deadline - 1);
        let mut stream = iced::runtime::task::into_stream(wake).unwrap();
        let event = tokio::time::timeout(Duration::from_secs(1), stream.next())
            .await
            .expect("expiry task must wake");
        let Some(iced::runtime::Action::Output(action @ Action::BrowserLapsed(at))) = event else {
            panic!("expected browser expiry message");
        };
        assert_eq!(at, deadline);
        drop(state.update(action));
        assert!(state.browser_held_at >= deadline);
        assert!(state.browser_lapse.is_none());
        assert_eq!(state.browser_matches()[0].pull_request.number, 1);
    }

    #[test]
    fn browser_rows_keep_the_destination_when_their_indicators_expire() {
        use cosmic::iced::Size;
        use cosmic::iced::advanced::{
            Layout, layout,
            widget::{Id, Operation, Tree},
        };

        #[derive(Default)]
        struct Text(Vec<String>);
        impl Operation for Text {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                visit(self);
            }

            fn text(&mut self, _: Option<&Id>, _: iced::Rectangle, text: &str) {
                self.0.push(text.to_owned());
            }
        }

        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let mut pr = pull_request(20);
        pr.status_check_rollup = Some(vec![crate::github::PullRequestCheckRollup::StatusContext {
            context: "CI".into(),
            state: RemoteValue("SUCCESS".into()),
            target_url: None,
            created_at: None,
        }]);
        let read_at = 1_000;
        let at = WorktreePullRequestState::Open.holds_until(Some(read_at));
        let words = |now| {
            let mut row = browser_row(
                &pr,
                Holds::at(now, Some(read_at)),
                Some("Needs your review"),
                false,
                false,
            );
            let mut tree = Tree::new(row.as_widget());
            let node = row.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, Size::new(320.0, 140.0)),
            );
            let mut text = Text::default();
            row.as_widget_mut()
                .operate(&mut tree, Layout::new(&node), &renderer, &mut text);
            text.0
        };
        let current = words(at - 1).join(" ");
        assert!(current.contains("Checks passing"), "{current}");
        assert!(current.contains("Needs your review"), "{current}");
        let lapsed = words(at).join(" ");
        assert!(lapsed.contains("Change 20"), "{lapsed}");
        assert!(lapsed.contains("#20"), "{lapsed}");
        assert!(!lapsed.contains("Checks passing"), "{lapsed}");
        assert!(!lapsed.contains("Needs your review"), "{lapsed}");
    }

    #[test]
    fn a_new_source_or_closed_lookup_rejects_old_browser_results() {
        let (mut state, _) = state();
        drop(state.set_source(Some(ReviewSource {
            repository: target(1).repository,
            worktree: "/repo".into(),
        })));
        let previous_list = state.list_request.generation;
        drop(state.set_source(None));
        drop(state.update(Action::ListLoaded {
            generation: previous_list,
            result: Ok(PullRequestPage {
                pull_requests: vec![pull_request(1)],
                next_cursor: None,
            }),
        }));
        assert_eq!(state.list, ListState::Idle);
        drop(state.set_source(Some(ReviewSource {
            repository: target(1).repository,
            worktree: "/repo".into(),
        })));
        drop(state.update(Action::OpenNumber(99)));
        let first = state.generation;
        drop(state.update(Action::OpenNumber(100)));
        assert_ne!(state.generation, first);
        drop(state.update(Action::TargetLoaded {
            generation: first,
            number: 99,
            result: Ok(target(99)),
        }));
        assert!(state.target.is_none());
        let second = state.generation;
        drop(state.update(Action::Close));
        drop(state.update(Action::TargetLoaded {
            generation: second,
            number: 100,
            result: Ok(target(100)),
        }));
        assert!(state.target.is_none());
    }

    #[test]
    fn git_entries_lead_and_github_marks_join_by_path() {
        let files = join_files(
            &[
                entry("src/lib.rs", ChangeKind::Modified),
                entry("docs/new.md", ChangeKind::Added),
            ],
            &PullRequestFiles {
                files: vec![
                    remote_file("src/lib.rs", true),
                    remote_file("only-on-github.txt", false),
                ],
                truncated: false,
            },
        );
        assert_eq!(
            files
                .iter()
                .map(|file| (file.entry.path.display().into_owned(), file.viewed))
                .collect::<Vec<_>>(),
            vec![
                ("src/lib.rs".to_owned(), true),
                ("docs/new.md".to_owned(), false),
                ("only-on-github.txt".to_owned(), false),
            ]
        );
        assert_eq!(files[2].entry.kind, ChangeKind::Modified);
    }

    #[test]
    fn folded_review_folder_hides_only_its_descendants_and_keeps_marks() {
        let (mut state, _) = state();
        open_with(
            &mut state,
            loaded(
                vec![
                    entry("src/nested/a.rs", ChangeKind::Modified),
                    entry("src/other.rs", ChangeKind::Modified),
                    entry("top.rs", ChangeKind::Modified),
                ],
                vec![remote_file("src/nested/a.rs", true)],
            ),
        );
        let paths = |state: &State| {
            visible_review_rows(&state.rows, &state.collapsed_directories)
                .map(|(_, row)| row.path.display().into_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            paths(&state),
            [
                "src",
                "src/nested",
                "src/nested/a.rs",
                "src/other.rs",
                "top.rs"
            ]
        );
        drop(state.update(Action::ToggleDirectory(
            RepoPath::parse("src/nested").unwrap(),
        )));
        assert_eq!(
            paths(&state),
            ["src", "src/nested", "src/other.rs", "top.rs"]
        );
        drop(state.update(Action::ToggleDirectory(RepoPath::parse("src").unwrap())));
        assert_eq!(paths(&state), ["src", "top.rs"]);
        drop(state.update(Action::ToggleDirectory(RepoPath::parse("src").unwrap())));
        assert_eq!(
            paths(&state),
            ["src", "src/nested", "src/other.rs", "top.rs"]
        );
        let tallies = directory_tallies(&state.rows, &state.files);
        let src = state
            .rows
            .iter()
            .position(|row| row.path == RepoPath::parse("src").unwrap())
            .unwrap();
        assert_eq!(tallies[src], (1, 2, 0));
    }

    #[test]
    fn directory_marks_tally_their_files() {
        let (mut state, _) = state();
        open_with(
            &mut state,
            loaded(
                vec![
                    entry("src/a.rs", ChangeKind::Modified),
                    entry("src/b.rs", ChangeKind::Modified),
                    entry("top.rs", ChangeKind::Modified),
                ],
                vec![remote_file("src/a.rs", true)],
            ),
        );
        let tallies = directory_tallies(&state.rows, &state.files);
        let src = state
            .rows
            .iter()
            .position(|row| row.file.is_none() && row.path == path("src"))
            .unwrap();
        assert_eq!(tallies[src], (1, 2, 0));
        assert_eq!(Mark::from_tally(1, 2), Mark::Mixed);
        assert_eq!(state.files_under(&path("src")).len(), 2);
        assert_eq!(state.progress(), (1, 3));
        assert_eq!(state.progress_label(), "1 of 3 viewed");
    }

    #[test]
    fn a_file_toggle_is_optimistic_and_settles_on_success() {
        let (mut state, api) = state();
        open_with(
            &mut state,
            loaded(vec![entry("a.rs", ChangeKind::Modified)], vec![]),
        );
        drop(state.update(Action::ToggleViewed(path("a.rs"))));
        assert!(state.files[0].viewed);
        assert_eq!(state.files[0].sync, ViewedSync::Pending);
        // A second toggle while pending is ignored rather than raced.
        drop(state.update(Action::ToggleViewed(path("a.rs"))));
        assert!(state.files[0].viewed);
        drop(state.update(Action::ViewedApplied {
            authority_revision: state.authority_revision,
            generation: state.generation,
            results: vec![(path("a.rs"), true, ViewedOutcome::Applied)],
        }));
        assert_eq!(state.files[0].sync, ViewedSync::Settled);
        assert!(state.notice.is_none());
        assert!(api.viewed.lock().unwrap().is_empty(), "the task never ran");
    }

    #[test]
    fn viewed_marks_and_queued_toggles_do_not_cross_a_refreshed_head() {
        let (mut state, _) = state();
        open_with(
            &mut state,
            loaded(vec![entry("a.rs", ChangeKind::Modified)], vec![]),
        );
        let queued = state.fenced(Action::ToggleViewed(path("a.rs")));
        let previous_revision = state.authority_revision;
        drop(state.update(Action::ToggleViewed(path("a.rs"))));
        assert_eq!(state.files[0].sync, ViewedSync::Pending);
        let mut next = loaded(vec![entry("a.rs", ChangeKind::Modified)], vec![]);
        next.context.head_oid = "d".repeat(40);
        next.range.head = Oid::parse("d".repeat(40)).unwrap();
        state.adopt(&next);
        assert!(!state.files[0].viewed);
        assert_eq!(state.files[0].sync, ViewedSync::Settled);
        drop(state.update(queued));
        drop(state.update(Action::ViewedApplied {
            generation: state.generation,
            authority_revision: previous_revision,
            results: vec![(path("a.rs"), true, ViewedOutcome::Applied)],
        }));
        assert!(!state.files[0].viewed);
        assert_eq!(state.files[0].sync, ViewedSync::Settled);
    }

    #[test]
    fn a_refused_mark_reverts_and_an_unknown_one_stands_unverified() {
        let (mut state, _) = state();
        open_with(
            &mut state,
            loaded(
                vec![
                    entry("a.rs", ChangeKind::Modified),
                    entry("b.rs", ChangeKind::Modified),
                ],
                vec![],
            ),
        );
        drop(state.update(Action::ToggleViewed(path("a.rs"))));
        drop(state.update(Action::ToggleViewed(path("b.rs"))));
        drop(state.update(Action::ViewedApplied {
            authority_revision: state.authority_revision,
            generation: state.generation,
            results: vec![
                (
                    path("a.rs"),
                    true,
                    ViewedOutcome::NotApplied("GitHub refused.".into()),
                ),
                (
                    path("b.rs"),
                    true,
                    ViewedOutcome::Unknown("Connection lost.".into()),
                ),
            ],
        }));
        assert!(!state.files[0].viewed);
        assert_eq!(state.files[0].sync, ViewedSync::Settled);
        assert!(state.files[1].viewed);
        assert_eq!(state.files[1].sync, ViewedSync::Unverified);
        assert_eq!(
            state.notice.as_deref(),
            Some(
                "1 of 2 files could not be marked. GitHub refused. 1 of 2 marks could not be confirmed yet and are checked again shortly. Connection lost."
            )
        );
        // A refresh that reports GitHub's truth reconciles the unverified mark.
        drop(state.update(Action::Refresh));
        drop(state.update(Action::Loaded {
            generation: state.generation,
            load: state.load_generation,
            result: Ok(Arc::new(loaded(
                vec![
                    entry("a.rs", ChangeKind::Modified),
                    entry("b.rs", ChangeKind::Modified),
                ],
                vec![remote_file("b.rs", false)],
            ))),
        }));
        assert!(!state.files[1].viewed);
        assert_eq!(state.files[1].sync, ViewedSync::Settled);
    }

    #[test]
    fn refresh_started_before_a_viewed_ack_cannot_undo_that_outcome() {
        for (initial, requested, outcome, expected, sync) in [
            (
                false,
                true,
                ViewedOutcome::Applied,
                true,
                ViewedSync::Settled,
            ),
            (
                true,
                false,
                ViewedOutcome::Applied,
                false,
                ViewedSync::Settled,
            ),
            (
                false,
                true,
                ViewedOutcome::NotApplied("refused".into()),
                false,
                ViewedSync::Settled,
            ),
            (
                false,
                true,
                ViewedOutcome::Unknown("lost receipt".into()),
                true,
                ViewedSync::Unverified,
            ),
        ] {
            let (mut state, _) = state();
            let snapshot = loaded(
                vec![entry("a.rs", ChangeKind::Modified)],
                vec![remote_file("a.rs", initial)],
            );
            open_with(&mut state, snapshot.clone());
            drop(state.update(Action::Refresh));
            drop(state.update(Action::ToggleViewed(path("a.rs"))));
            drop(state.update(Action::ViewedApplied {
                generation: state.generation,
                authority_revision: state.authority_revision,
                results: vec![(path("a.rs"), requested, outcome)],
            }));
            finish_load(&mut state, snapshot.clone());
            assert_eq!(
                (state.files[0].viewed, state.files[0].sync),
                (expected, sync),
                "an older refresh cannot undo the newer mutation outcome"
            );
            // A genuinely subsequent read still accepts a change from another
            // GitHub window, instead of pinning this local mark indefinitely.
            drop(state.update(Action::Refresh));
            finish_load(&mut state, snapshot);
            assert_eq!(state.files[0].viewed, initial);
            assert_eq!(state.files[0].sync, ViewedSync::Settled);
        }
    }

    #[test]
    fn a_refresh_keeps_a_pending_mark_over_the_older_answer() {
        let (mut state, _) = state();
        open_with(
            &mut state,
            loaded(vec![entry("a.rs", ChangeKind::Modified)], vec![]),
        );
        drop(state.update(Action::ToggleViewed(path("a.rs"))));
        drop(state.update(Action::Refresh));
        assert!(state.refreshing);
        drop(state.update(Action::Loaded {
            generation: state.generation,
            load: state.load_generation,
            result: Ok(Arc::new(loaded(
                vec![entry("a.rs", ChangeKind::Modified)],
                vec![remote_file("a.rs", false)],
            ))),
        }));
        assert!(!state.refreshing);
        assert!(state.files[0].viewed);
        assert_eq!(state.files[0].sync, ViewedSync::Pending);
    }

    #[test]
    fn file_navigation_skips_hidden_viewed_rows_and_reveals_collapsed_ancestors() {
        let (mut state, _) = state();
        open_with(
            &mut state,
            loaded(
                vec![
                    entry("a.rs", ChangeKind::Modified),
                    entry("b.rs", ChangeKind::Modified),
                    entry("src/c.rs", ChangeKind::Modified),
                ],
                vec![],
            ),
        );
        drop(state.update(Action::SetFileListMode(FileListMode::Flat)));
        state.files[1].viewed = true;
        state.hide_viewed = true;
        state.select_file(path("a.rs"));
        state.collapsed_directories.insert(path("src"));
        drop(state.update(Action::NextFile));
        assert_eq!(state.selected, Some(path("src/c.rs")));
        assert!(!state.collapsed_directories.contains(&path("src")));
        drop(state.update(Action::PreviousFile));
        assert_eq!(state.selected, Some(path("a.rs")));
        // An optimistic mark hides the current file before advancing; retain
        // its position so navigation does not jump back to the first file.
        state.select_file(path("b.rs"));
        drop(state.update(Action::NextFile));
        assert_eq!(state.selected, Some(path("src/c.rs")));
    }

    #[test]
    fn next_unviewed_wraps_past_viewed_and_collapsed_files_in_both_layouts() {
        let (mut state, _) = state();
        open_with(
            &mut state,
            loaded(
                vec![
                    entry("a.rs", ChangeKind::Modified),
                    entry("src/b.rs", ChangeKind::Modified),
                    entry("z.rs", ChangeKind::Modified),
                ],
                vec![],
            ),
        );
        state.files[0].viewed = true;
        state.collapsed_directories.insert(path("src"));
        state.select_file(path("z.rs"));
        drop(state.update(Action::NextUnviewed));
        assert_eq!(state.selected, Some(path("src/b.rs")));
        assert!(!state.collapsed_directories.contains(&path("src")));
        state.collapsed_directories.insert(path("src"));
        drop(state.update(Action::SetFileListMode(FileListMode::Flat)));
        assert!(
            state
                .rows
                .iter()
                .all(|row| row.file.is_some() && row.depth == 0)
        );
        assert_eq!(&*state.rows[1].label, "src/b.rs");
        drop(state.update(Action::NextUnviewed));
        assert_eq!(state.selected, Some(path("z.rs")));
        state.files.iter_mut().for_each(|file| file.viewed = true);
        drop(state.update(Action::NextUnviewed));
        assert_eq!(state.selected, Some(path("z.rs")));
        drop(state.update(Action::SetFileListMode(FileListMode::Tree)));
        assert!(state.collapsed_directories.contains(&path("src")));
        assert!(state.rows.iter().any(|row| row.file.is_none()));
        state.files.clear();
        state.rebuild_rows();
        drop(state.update(Action::NextUnviewed));
    }

    #[test]
    fn selection_opens_files_against_the_fetched_range_and_walks_the_tree() {
        let (mut state, _) = state();
        open_with(
            &mut state,
            loaded(
                vec![
                    entry("z.rs", ChangeKind::Modified),
                    entry("src/a.rs", ChangeKind::Modified),
                ],
                vec![],
            ),
        );
        assert_eq!(
            state.take_effects(),
            vec![Effect::SelectionChanged(Some(1))]
        );
        drop(state.update(Action::NextFile));
        // Tree order puts the directory first.
        assert_eq!(state.selected, Some(path("src/a.rs")));
        let effects = state.take_effects();
        assert!(matches!(
            &effects[..],
            [Effect::OpenFile { path, basis: DiffBasis::PullRequest { number: 1, .. }, .. }]
                if *path == self::path("src/a.rs")
        ));
        drop(state.update(Action::NextFile));
        assert_eq!(state.selected, Some(path("z.rs")));
        drop(state.update(Action::NextFile));
        assert_eq!(state.selected, Some(path("z.rs")));
        assert_eq!(state.take_effects().len(), 1);
        drop(state.update(Action::PreviousFile));
        assert_eq!(state.selected, Some(path("src/a.rs")));
        drop(state.update(Action::ToggleViewedAndAdvance));
        assert!(state.files[1].viewed);
        assert_eq!(state.selected, Some(path("z.rs")));
    }

    #[test]
    fn a_stale_load_or_mark_for_another_target_is_dropped() {
        let (mut state, _) = state();
        drop(state.update(Action::Open(target(1))));
        let generation = state.generation;
        let load = state.load_generation;
        drop(state.update(Action::Close));
        assert_eq!(
            state.take_effects().last(),
            Some(&Effect::SelectionChanged(None))
        );
        drop(state.update(Action::Loaded {
            generation,
            load,
            result: Ok(Arc::new(loaded(
                vec![entry("a.rs", ChangeKind::Modified)],
                vec![],
            ))),
        }));
        assert!(state.files.is_empty());
        assert_eq!(state.load, LoadState::Idle);
        drop(state.update(Action::Open(target(2))));
        drop(state.update(Action::ViewedApplied {
            authority_revision: state.authority_revision,
            generation,
            results: vec![(path("a.rs"), true, ViewedOutcome::Applied)],
        }));
        assert_eq!(state.load, LoadState::Loading);
    }

    #[test]
    fn a_selected_file_that_leaves_the_range_closes_the_viewer() {
        let (mut state, _) = state();
        open_with(
            &mut state,
            loaded(vec![entry("a.rs", ChangeKind::Modified)], vec![]),
        );
        drop(state.update(Action::SelectFile(path("a.rs"))));
        drop(state.take_effects());
        drop(state.update(Action::Refresh));
        drop(state.update(Action::Loaded {
            generation: state.generation,
            load: state.load_generation,
            result: Ok(Arc::new(loaded(
                vec![entry("b.rs", ChangeKind::Modified)],
                vec![],
            ))),
        }));
        assert_eq!(state.selected, None);
        assert_eq!(state.take_effects(), vec![Effect::CloseFile]);
    }

    #[test]
    fn closing_with_a_file_open_closes_the_viewer_too() {
        let (mut state, _) = state();
        open_with(
            &mut state,
            loaded(vec![entry("a.rs", ChangeKind::Modified)], vec![]),
        );
        drop(state.update(Action::SelectFile(path("a.rs"))));
        drop(state.take_effects());
        drop(state.update(Action::Close));
        assert_eq!(
            state.take_effects(),
            vec![Effect::CloseFile, Effect::SelectionChanged(None)]
        );
        // Already closed: nothing to tell the shell.
        drop(state.update(Action::Close));
        assert_eq!(state.take_effects(), vec![]);
    }

    #[test]
    fn checkout_uses_the_loaded_commit_and_refuses_stale_or_offline_authority() {
        let (mut state, _) = state();
        open_with(
            &mut state,
            loaded(vec![entry("a.rs", ChangeKind::Modified)], vec![]),
        );
        state.take_effects();
        let action = state.fenced(Action::Checkout);
        drop(state.update(action.clone()));
        let effects = state.take_effects();
        let [Effect::Checkout(target)] = effects.as_slice() else {
            panic!("checkout effect");
        };
        assert_eq!(target.repository, PathBuf::from("/repo"));
        assert_eq!(target.head.as_str(), "a".repeat(40));
        assert_eq!(target.suggested_branch(), "feature");
        state.context = None;
        drop(state.update(Action::Checkout));
        assert!(state.take_effects().is_empty());
        state.authority_revision += 1;
        drop(state.update(action));
        assert!(state.take_effects().is_empty());
    }

    /// A device window's review can't check its pull request out: the
    /// button says how to on the device, and asking anyway says so too,
    /// as information rather than a failure, with nothing prepared here.
    #[test]
    fn a_device_review_says_where_to_check_out_instead() {
        let (mut state, _) = state();
        open_with(
            &mut state,
            loaded(vec![entry("a.rs", ChangeKind::Modified)], vec![]),
        );
        state.take_effects();
        assert_eq!(state.checkout_guidance(), None);
        state.set_checkout_device(Some("studio".into()));
        let guidance = state.checkout_guidance().unwrap();
        assert!(
            guidance.contains("\"gh pr checkout 1\"") && guidance.contains("on studio"),
            "{guidance}"
        );
        let action = state.fenced(Action::Checkout);
        drop(state.update(action));
        assert!(state.take_effects().is_empty());
        assert_eq!(state.notice.as_deref(), Some(guidance.as_str()));
        assert!(!guidance.contains("Could not"));
    }

    /// A refresh after the head moved re-fetches the range; a file still in
    /// it is reopened against the new head so the viewer is not left on
    /// the old diff.
    #[test]
    fn a_refresh_that_moves_the_head_reopens_the_selected_file() {
        let (mut state, _) = state();
        open_with(
            &mut state,
            loaded(vec![entry("a.rs", ChangeKind::Modified)], vec![]),
        );
        drop(state.update(Action::SelectFile(path("a.rs"))));
        drop(state.take_effects());

        drop(state.update(Action::Refresh));
        let unchanged = loaded(vec![entry("a.rs", ChangeKind::Modified)], vec![]);
        drop(state.update(Action::Loaded {
            generation: state.generation,
            load: state.load_generation,
            result: Ok(Arc::new(unchanged)),
        }));
        assert_eq!(state.take_effects(), vec![], "same range, nothing to redo");

        drop(state.update(Action::Refresh));
        let mut moved = loaded(vec![entry("a.rs", ChangeKind::Modified)], vec![]);
        moved.range.head = Oid::parse("d".repeat(40)).unwrap();
        drop(state.update(Action::Loaded {
            generation: state.generation,
            load: state.load_generation,
            result: Ok(Arc::new(moved)),
        }));
        assert_eq!(state.selected, Some(path("a.rs")));
        assert!(matches!(
            &state.take_effects()[..],
            [Effect::OpenFile { path, .. }] if *path == self::path("a.rs")
        ));
    }

    /// A refresh that inserts a pull request above a held row shifts every
    /// row down one position. The press must stay with the pull request it
    /// started on rather than selecting whichever number now occupies it.
    #[test]
    fn refresh_cannot_move_a_held_row_press_to_another_pull_request() {
        use crate::ui_controls::accessibility_probe::headless_renderer;
        use cosmic::iced::advanced::clipboard;
        use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
        use cosmic::iced::{Event, Point, Size, mouse};

        let mut renderer = headless_renderer();
        let mut cache = Cache::new();
        let mut frame = |numbers: &[u64], event: mouse::Event| {
            let pull_requests = numbers
                .iter()
                .copied()
                .map(pull_request)
                .collect::<Vec<_>>();
            let rows = pull_requests
                .iter()
                .map(|pull_request| browser_row(pull_request, Holds::default(), None, false, false))
                .collect::<Vec<_>>();
            let mut ui = UserInterface::build(
                widget::column::with_children(rows).width(Length::Fixed(320.0)),
                Size::new(320.0, 400.0),
                std::mem::replace(&mut cache, Cache::new()),
                &mut renderer,
            );
            let mut messages = Vec::new();
            let _ = ui.update(
                &[Event::Mouse(event)],
                mouse::Cursor::Available(Point::new(160.0, 10.0)),
                &mut renderer,
                &mut clipboard::Null,
                &mut messages,
            );
            cache = ui.into_cache();
            messages
        };
        let press = mouse::Event::ButtonPressed(mouse::Button::Left);
        let release = mouse::Event::ButtonReleased(mouse::Button::Left);

        assert!(frame(&[7, 9], press).is_empty());
        assert!(frame(&[8, 7, 9], release).is_empty());
        assert!(frame(&[8, 7, 9], press).is_empty());
        assert!(matches!(
            frame(&[8, 7, 9], release).as_slice(),
            [Action::Select(8)]
        ));
    }

    #[test]
    fn the_own_list_resolves_numbers_to_targets() {
        let (mut state, _) = state();
        drop(state.set_source(Some(ReviewSource {
            repository: GitHubRepoKey::new("github.com", None, "o", "r").unwrap(),
            worktree: PathBuf::from("/repo"),
        })));
        assert_eq!(state.list, ListState::Loading);
        drop(state.update(Action::ListLoaded {
            generation: state.list_request.generation,
            result: Ok(PullRequestPage {
                pull_requests: vec![pull_request(7)],
                next_cursor: None,
            }),
        }));
        assert!(state.listed_target(8).is_none());
        drop(state.update(Action::Select(7)));
        assert_eq!(
            state
                .target
                .as_ref()
                .map(|target| target.pull_request.number),
            Some(7)
        );
        drop(state.set_source(None));
        assert!(state.target.is_none());
        assert_eq!(state.list, ListState::Idle);
    }

    #[test]
    fn apply_repository_effects_routes_runtime_and_shell_effects() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut runtime =
            crate::repository_widget::RepositoryRuntime::new(crate::model::RepositoryView {
                project: crate::model::ProjectId::new(),
                repository: dir.path().to_path_buf(),
                worktree: dir.path().to_path_buf(),
                selected_file: None,
            });
        let (mut state, _) = state();
        let url = Url::parse("https://github.com/org/repo/pull/42").unwrap();
        let checkout = CheckoutTarget::read_only(
            dir.path().to_path_buf(),
            42,
            Oid::parse("0123456789abcdef0123456789abcdef01234567").unwrap(),
        );
        state.effects = vec![
            Effect::NextChange,
            Effect::PreviousChange,
            Effect::CloseFile,
            Effect::RevealFileDiscussion,
            Effect::OpenUrl(url.clone()),
            Effect::Checkout(checkout.clone()),
            Effect::OpenCheckout(dir.path().to_path_buf()),
            Effect::SelectionChanged(Some(42)),
        ];

        let applied = state.apply_repository_effects(crate::model::CardId::new(), &mut runtime);
        assert!(state.take_effects().is_empty());
        assert_eq!(applied.repository_tasks.len(), 4);
        assert_eq!(applied.open_urls, vec![url]);
        assert_eq!(applied.checkout, Some(checkout));
        assert_eq!(applied.open_checkout, Some(dir.path().to_path_buf()));
        assert_eq!(applied.selection_changed, Some(Some(42)));
    }
}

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
mod browser_window_tests {
    use super::*;
    #[test]
    fn loaded_pr_window_is_bounded_and_reaches_the_end() {
        let row = design::PULL_REQUEST_BROWSER_ROW_HEIGHT;
        let window = BROWSER_ROWS.built(5000.0 * row, BROWSER_VIEW, 10_000);
        // A view's worth either side of the view.
        assert!(
            window.len() as f32 <= 3.0 * BROWSER_VIEW / row + 2.0,
            "{window:?}"
        );
        assert!(window.contains(&5000));
        assert_eq!(
            BROWSER_ROWS.built(f32::MAX, BROWSER_VIEW, 10_000).end,
            10_000
        );
        assert!(BROWSER_ROWS.built(10.0, BROWSER_VIEW, 0).is_empty());
    }
}
