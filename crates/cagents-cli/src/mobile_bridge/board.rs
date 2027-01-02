//! Work in progress for the phone ([`api::Feature::Work`]): the branches and
//! pull requests the desktop's Work lists, and what each says and changes.
//!
//! The list is the daemon's board, held to the same candidates and named in
//! the same words as on the desktop. What an item changes is read by the
//! daemon's own Git and gh, which have the person's environment, where this
//! process has only what sshd gave it.
//!
//! The phone never names a place on this computer. An item is named by an ID
//! the list gave it, looked up on the board as it is when asked; a committed
//! file is read from commits the repository has, never from the checkout; and
//! an uncommitted one only when Git lists it as changed there, so a phone can't
//! read a file the person had Git ignore by naming it.

use std::collections::BTreeMap;

use cagents_mobile_api as api;
use cagents_work_client::{
    BOARD_TIMEOUT, FRESH_BOARD_TIMEOUT, next_work_board, request as work_request, watch_work,
};
use sha2::{Digest, Sha256};

use cagents::{
    control::{ControlClient, ControlError},
    device_service::{Operation, Reply as DeviceReply},
    digest::hex,
    github::{PullRequest, is_connection_failure},
    github_identity::PullRequestKey,
    repository::{
        ChangeArea, ChangeKind, ChangedPath, CommitSummary, DiffBasis, DiffContent, DiffRequest,
        DiffSide, HistoryRevision, Oid, PullRequestFetch, RepoPath, RepositoryReply,
        RepositoryRequest, RepositorySnapshot, ReviewAnswer, ReviewOperation, SnapshotOptions,
        SnapshotRead, ValidatedBranchName, ValidatedRefName, WorkRange,
    },
    unified_diff::unified,
    work::{
        Board, CheckState, Checks, Column, Forge, Item, Project, PullRequestState,
        Request as WorkRequest, Response, Review, Scope, Session,
        holders::Holders,
        next_step::{Going, Need, NextStep, next_step},
    },
};

use super::{
    Failure, bad_request, daemon_lost, not_found, not_given, now_unix_ms, overview, translate,
};

/// The most files one answer lists, committed and uncommitted together.
pub(super) const MAX_FILES: usize = 1_000;
/// The most of one commit's message a phone is sent, in bytes.
const MAX_MESSAGE_BYTES: usize = 8 * 1024;
/// How much of a patch one page holds, in bytes.
const PATCH_PAGE_BYTES: usize = 64 * 1024;
/// The most text a file's two sides may hold and still be compared for a
/// phone, in bytes.
const MAX_COMPARED_BYTES: usize = 2 * 1024 * 1024;
/// The longest file path a request may name, in bytes.
const MAX_PATH_BYTES: usize = 4 * 1024;

/// The list, followed as the daemon publishes its boards.
#[derive(Default)]
pub struct Topic {
    revision: u64,
    board: Option<Board>,
}

/// Who holds the board's items and what became of the problems of its pull
/// requests. The daemon sends the board again when either changes. `None` from
/// one that predates them or refuses to say, which takes only this from the
/// list: what comes next isn't guessed without knowing whose work it is.
fn holders(control: &mut ControlClient) -> Result<Option<Holders>, ControlError> {
    match control.work_holders(Scope::All) {
        Ok(holders) => Ok(holders),
        Err(error @ ControlError::Remote { .. }) => {
            tracing::debug!(%error, "who holds the work can't be read");
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

/// `board` as the phone is told it, with what the daemon knows beside it.
fn work(control: &mut ControlClient, mut board: Board) -> Result<api::Event, ControlError> {
    let holders = holders(control)?;
    cagents::work::tell_standings(&mut board, &overview::read_standings(control)?);
    Ok(api::Event::Work(list(
        &board,
        holders.as_ref(),
        now_unix_ms(),
    )))
}

/// Has the daemon read every project and GitHub again, which its watchers
/// then hear of.
pub(super) fn refresh(control: &mut ControlClient) {
    let fresh = WorkRequest::Board {
        scope: Scope::All,
        fresh: true,
    };
    if let Err(error) = work_request(control, fresh, FRESH_BOARD_TIMEOUT) {
        tracing::debug!(%error, "the board couldn't be read again");
    }
}

impl overview::Topic for Topic {
    fn open(&mut self, control: &mut ControlClient) -> Result<api::Event, Failure> {
        let (revision, board) = watch_work(control).map_err(daemon_lost)?;
        self.revision = revision;
        work(control, board).map_err(daemon_lost)
    }

    fn changed(&mut self, control: &mut ControlClient) -> Result<(), ControlError> {
        let (revision, board) = next_work_board(control, self.revision)?;
        self.revision = revision;
        self.board = Some(board);
        Ok(())
    }

    fn read(&mut self, control: &mut ControlClient) -> Result<api::Event, ControlError> {
        let board = self.board.take().expect("read follows a change");
        work(control, board)
    }
}

/// What there is to go through on `board`, last touched first: its candidates,
/// and what was left in a project's main checkout.
fn list(board: &Board, holders: Option<&Holders>, now_unix_ms: u64) -> api::Work {
    let mut items: Vec<_> = board
        .items
        .iter()
        .filter_map(|item| {
            let project = board
                .projects
                .iter()
                .find(|project| project.repository == item.project)?;
            (item.is_candidate(project) || item.is_left_in_main_checkout(project)).then(|| {
                api::WorkItem {
                    sent_back: holders.and_then(|holders| problems(item, holders)),
                    next_step: holders.and_then(|holders| next(item, holders, now_unix_ms)),
                    ..match landing_branch(item, project) {
                        Some(branch) => left_on(branch, item),
                        None => work_item(item),
                    }
                }
            })
        })
        .collect();
    items.sort_by(|a, b| {
        b.touched_at
            .cmp(&a.touched_at)
            .then_with(|| a.title.cmp(&b.title))
            .then_with(|| a.id.cmp(&b.id))
    });
    api::Work {
        projects: board
            .projects
            .iter()
            .map(|project| api::WorkProject {
                id: translate::path_text(&project.repository),
                name: project.name.clone(),
                reading: reading(project),
                problem: problem(project),
            })
            .collect(),
        items,
    }
}

/// Whether a project's branches or pull requests have yet to be read once.
fn reading(project: &Project) -> bool {
    (project.scanned_at_unix_ms.is_none() && project.scan_error.is_none())
        || matches!(project.forge, Forge::Pending)
}

/// What keeps a project's work from being listed whole and as it is now.
fn problem(project: &Project) -> Option<String> {
    if let Some(error) = &project.scan_error {
        return Some(format!("Couldn't read its branches: {error}"));
    }
    match &project.forge {
        Forge::Unavailable { reason }
        | Forge::Synced {
            error: Some(reason),
            ..
        } => Some(
            unreachable_github(reason)
                .unwrap_or_else(|| format!("Couldn't read its pull requests: {reason}")),
        ),
        Forge::Pending | Forge::NotGitHub | Forge::Synced { error: None, .. } => None,
    }
}

/// What to say when `reason` is that this computer can't connect to GitHub.
/// The phone reached the computer, so it names which of the two is cut off.
pub(super) fn unreachable_github(reason: &str) -> Option<String> {
    is_connection_failure(reason).then(|| {
        let computer = cagents::mobile::host_name();
        format!(
            "{} can't reach GitHub.",
            computer.as_deref().unwrap_or("The computer")
        )
    })
}

/// What became of the problems of the item's pull request, while it is open.
fn problems(item: &Item, holders: &Holders) -> Option<api::SentBack> {
    let pull_request = item
        .pull_request
        .as_ref()
        .filter(|pull_request| pull_request.state == PullRequestState::Open)?;
    let sent = holders.sent_back(&item.project, pull_request.number)?;
    Some(api::SentBack {
        text: sent.label()?,
        needs_you: sent.needs_you(),
    })
}

/// What comes next for the item, by the rule every view shares.
fn next(item: &Item, holders: &Holders, now_unix_ms: u64) -> Option<api::NextStep> {
    let sent_back = item
        .pull_request
        .as_ref()
        .and_then(|pull_request| holders.sent_back(&item.project, pull_request.number));
    let step = |holder| next_step(item, holder, sent_back, now_unix_ms);
    let mut next = step(holders.still_on(&item.project, &item.key, now_unix_ms));
    if let Some(NextStep::NeedsYou(
        Need::ChangesRequested | Need::Conflicts | Need::ChecksFailed(_),
    )) = next
        && let Some(going @ NextStep::UnderWay(_)) = step(holders.of(&item.project, &item.key))
    {
        // An agent that went on is given these once it rests.
        next = Some(going);
    }
    let step = next?;
    Some(api::NextStep {
        group: match step {
            NextStep::NeedsYou(_) => api::NextStepGroup::NeedsYou,
            NextStep::ReadyToMerge(_) => api::NextStepGroup::ReadyToMerge,
            NextStep::UnderWay(_) => api::NextStepGroup::UnderWay,
        },
        reason: (!says(item, &step)).then(|| step.reason()),
    })
}

/// Whether what the phone is told of the item says by itself why it stands
/// at `step`.
fn says(item: &Item, step: &NextStep) -> bool {
    let agent = |on: fn(&Session) -> bool| {
        item.sessions
            .iter()
            .any(|session| session.provider.is_some() && on(session))
    };
    match step {
        // Its agent can work elsewhere than in its checkout.
        NextStep::NeedsYou(Need::Answer) => agent(Session::waits_on_user),
        NextStep::UnderWay(Going::AtWork) => agent(Session::at_work),
        NextStep::NeedsYou(
            Need::ChangesRequested
            | Need::Conflicts
            | Need::ChecksFailed(_)
            | Need::ChecksCancelled,
        )
        | NextStep::ReadyToMerge(_)
        | NextStep::UnderWay(Going::ChecksRunning(_)) => true,
        // The phone says what isn't pushed last, where a row may cut it off.
        NextStep::NeedsYou(Need::Unpushed | Need::Problem(_)) | NextStep::UnderWay(_) => false,
    }
}

/// The branch the project's work lands on, where `item` is what was left on it
/// in the main checkout. With no default branch known, that checkout is on what
/// everything else started from.
pub(super) fn landing_branch<'a>(item: &'a Item, project: &Project) -> Option<&'a str> {
    item.branch.as_deref().filter(|branch| {
        item.is_left_in_main_checkout(project)
            && (project.base.is_none() || project.is_default_branch(branch))
    })
}

/// What was left on `branch`, which work lands on, called by its name: what an
/// agent there or its first commit is about isn't what the branch is.
fn left_on(branch: &str, item: &Item) -> api::WorkItem {
    let unpushed = match item
        .comparison
        .as_ref()
        .map_or(0, |compared| compared.ahead)
    {
        0 => None,
        1 => Some("Has 1 commit that isn\u{2019}t pushed.".into()),
        commits => Some(format!("Has {commits} commits that aren\u{2019}t pushed.")),
    };
    api::WorkItem {
        title: branch.into(),
        // The phone counts what isn't committed by itself.
        summary: unpushed,
        ..work_item(item)
    }
}

fn work_item(item: &Item) -> api::WorkItem {
    const MINUTE_MS: u64 = 60_000;
    api::WorkItem {
        id: item_id(item),
        project: translate::path_text(&item.project),
        title: item.title().into_owned(),
        summary: item.summary.clone(),
        // The board also names the branch of a pull request that isn't here.
        branch: item.head.as_ref().and(item.branch.clone()),
        pull_request: item
            .pull_request
            .as_ref()
            .map(|pull_request| api::WorkPullRequest {
                number: pull_request.number,
                url: pull_request.url.clone(),
                state: state(pull_request.state),
                draft: pull_request.draft,
                review: pull_request.review.map(review),
                checks: pull_request.checks.and_then(check_counts),
                conflicts: pull_request.mergeable == Some(false),
                updated_at: pull_request.updated_at_unix_ms(),
            }),
        size: item.size().map(|size| api::WorkSize {
            added_lines: size.additions,
            removed_lines: size.deletions,
            files: size.files,
        }),
        uncommitted: item.dirty.as_ref().map_or(0, |dirty| dirty.paths),
        unpushed: unpushed(item),
        // A working agent touches its branch all the time. To the minute is
        // all a list says of it, and spares the phone the rest.
        touched_at: item
            .touched_at_unix_ms()
            .map(|at| at / MINUTE_MS * MINUTE_MS),
        stale: item.column == Column::Stale,
        sessions: item
            .sessions
            .iter()
            .map(|session| session.id.to_string())
            .collect(),
        sent_back: None,
        next_step: None,
    }
}

/// Whether the computer has commits that the item's pull request lacks.
fn unpushed(item: &Item) -> bool {
    item.head_comparison
        .as_ref()
        .is_some_and(|comparison| comparison.unpushed())
}

/// Names an item without saying where it is: the same for as long as its
/// branch or checkout keeps its name.
pub(super) fn item_id(item: &Item) -> String {
    let mut hash = Sha256::new();
    hash.update(item.project.as_os_str().as_encoded_bytes());
    hash.update([0]);
    hash.update(item.key.storage_key());
    hex(&hash.finalize()[..16])
}

fn state(state: PullRequestState) -> api::PullRequestState {
    match state {
        PullRequestState::Open => api::PullRequestState::Open,
        PullRequestState::Merged => api::PullRequestState::Merged,
        PullRequestState::Closed => api::PullRequestState::Closed,
    }
}

fn review(review: Review) -> api::ReviewState {
    match review {
        Review::Approved => api::ReviewState::Approved,
        Review::ChangesRequested => api::ReviewState::ChangesRequested,
        Review::Required => api::ReviewState::Required,
    }
}

/// `None` for a pull request with no checks, which GitHub reports as none in
/// any state.
fn check_counts(checks: Checks) -> Option<api::CheckCounts> {
    checks.outcome()?;
    Some(api::CheckCounts {
        passed: checks.passed,
        failed: checks.failed,
        pending: checks.pending,
        cancelled: checks.cancelled,
        skipped: checks.skipped,
    })
}

/// A read of one listed item, whose parameters have been checked on their
/// own.
#[derive(Debug)]
pub enum Read {
    PullRequest {
        item: String,
    },
    Changes {
        item: String,
        range: Option<Range>,
    },
    File {
        item: String,
        path: String,
        from: Option<String>,
        range: Option<Range>,
        cursor: Option<Cursor>,
    },
}

/// The two commits a comparison is between, as the phone is given them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Range {
    base: Oid,
    head: Oid,
}

impl Range {
    fn parse(range: &str) -> Result<Self, api::Error> {
        range
            .split_once("..")
            .and_then(|(base, head)| {
                Some(Self {
                    base: Oid::parse_object(base).ok()?,
                    head: Oid::parse_object(head).ok()?,
                })
            })
            .ok_or_else(|| bad_request("Name the commits as the computer named them."))
    }
}

impl std::fmt::Display for Range {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}..{}", self.base, self.head)
    }
}

/// Where the next page of a patch begins, and which patch it is of: an
/// uncommitted file can change between two pages.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cursor {
    patch: String,
    offset: usize,
}

impl Cursor {
    fn parse(cursor: &str) -> Result<Self, api::Error> {
        cursor
            .split_once(':')
            .and_then(|(patch, offset)| {
                Some(Self {
                    patch: patch.to_owned(),
                    offset: offset.parse().ok()?,
                })
            })
            .ok_or_else(changed_meanwhile)
    }
}

fn changed_meanwhile() -> api::Error {
    api::Error {
        open_url: None,
        code: api::ErrorCode::BadRequest,
        message: "The file changed while it was being read; open it again.".into(),
    }
}

impl Read {
    /// The read `call` asks for, or why its parameters don't fit; `None` for
    /// a call that isn't one of these.
    pub fn of(call: api::Call) -> Option<Result<Self, api::Error>> {
        let range = |range: Option<String>| range.as_deref().map(Range::parse).transpose();
        Some(match call {
            api::Call::ReadPullRequest { item } => Ok(Self::PullRequest { item }),
            api::Call::ReadWorkChanges { item, range: given } => {
                range(given).map(|range| Self::Changes { item, range })
            }
            api::Call::ReadWorkFile {
                item,
                path,
                from,
                range: given,
                cursor,
            } => (|| {
                if path.len() > MAX_PATH_BYTES
                    || from
                        .as_ref()
                        .is_some_and(|from| from.len() > MAX_PATH_BYTES)
                {
                    return Err(bad_request("The file's path is too long."));
                }
                Ok(Self::File {
                    item,
                    path,
                    from,
                    range: range(given)?,
                    cursor: cursor.as_deref().map(Cursor::parse).transpose()?,
                })
            })(),
            _ => return None,
        })
    }

    fn item(&self) -> &str {
        match self {
            Self::PullRequest { item } | Self::Changes { item, .. } | Self::File { item, .. } => {
                item
            }
        }
    }

    pub fn run(self, control: &mut ControlClient) -> Result<api::Reply, api::Error> {
        let board = read(control)?;
        self.answer(&board, control)
    }

    /// Answers from an item of `board`, reading its checkout and its pull
    /// request through `repository`.
    fn answer(
        self,
        board: &Board,
        repository: &mut impl Repository,
    ) -> Result<api::Reply, api::Error> {
        let mut reader = Reader::of(board, self.item(), repository)?;
        match self {
            Self::PullRequest { .. } => {
                let pull_request = reader.pull_request()?;
                Ok(api::Reply {
                    pull_request: Some(Box::new(page(&pull_request))),
                    ..Default::default()
                })
            }
            Self::Changes { range, .. } => {
                let changes = reader.changes(range)?;
                Ok(api::Reply {
                    changes: Some(Box::new(changes)),
                    ..Default::default()
                })
            }
            Self::File {
                path,
                from,
                range,
                cursor,
                ..
            } => {
                let sides = match range {
                    Some(range) => reader.committed(&path, from.as_deref(), range)?,
                    None => reader.uncommitted(&path)?,
                };
                Ok(api::Reply {
                    page: Some(Box::new(patch_page(sides, cursor)?)),
                    ..Default::default()
                })
            }
        }
    }
}

/// The daemon's board as it is now.
pub(super) fn read(control: &mut ControlClient) -> Result<Board, api::Error> {
    let board = WorkRequest::Board {
        scope: Scope::All,
        fresh: false,
    };
    match work_request(control, board, BOARD_TIMEOUT).map_err(unread)? {
        Response::Board(board) => Ok(board),
        _ => Err(unavailable(
            "The computer's cagents background service answered something else.",
        )),
    }
}

/// What reads the computer's checkouts and their pull requests: its daemon.
pub(super) trait Repository {
    fn ask(&mut self, request: RepositoryRequest) -> Result<RepositoryReply, api::Error>;
}

impl Repository for ControlClient {
    fn ask(&mut self, request: RepositoryRequest) -> Result<RepositoryReply, api::Error> {
        let request = serde_json::to_string(&request)
            .map_err(|error| unavailable(&format!("Couldn't ask for it: {error}")))?;
        match self
            .device_operation(Operation::Repository(request))
            .map_err(unread)?
        {
            DeviceReply::Repository(reply) => serde_json::from_str(&reply)
                .map_err(|error| unavailable(&format!("The answer can't be read: {error}"))),
            _ => Err(unavailable(
                "The computer's cagents background service answered something else.",
            )),
        }
    }
}

pub(super) fn unavailable(message: &str) -> api::Error {
    api::Error {
        open_url: None,
        code: api::ErrorCode::Unavailable,
        message: message.into(),
    }
}

/// Why a read the daemon was asked for has no answer: what the daemon says,
/// which for a failed command is what Git or gh said.
pub(super) fn unread(error: ControlError) -> api::Error {
    match error {
        ControlError::Remote { message, .. } => unavailable(&message),
        error => not_given(error),
    }
}

/// A reply that isn't the one its request has.
pub(super) fn unexpected(message: String) -> api::Error {
    unavailable(&message)
}

/// The item of `board` that the phone knows as `id`.
pub(super) fn listed<'a>(board: &'a Board, id: &str) -> Result<&'a Item, api::Error> {
    board
        .items
        .iter()
        .find(|item| item_id(item) == id)
        .ok_or_else(|| not_found("This work is no longer on the computer."))
}

/// The pull request of the item of `board` that the phone knows as `id`.
pub(super) fn pull_request_of(board: &Board, id: &str) -> Result<PullRequestKey, api::Error> {
    pull_request_key(listed(board, id)?)
}

fn pull_request_key(item: &Item) -> Result<PullRequestKey, api::Error> {
    let pull_request = item
        .pull_request
        .as_ref()
        .ok_or_else(|| not_found("This branch has no pull request."))?;
    PullRequestKey::from_url(&pull_request.url).map_err(|error| unavailable(&error))
}

pub(super) struct Reader<'a, R> {
    pub(super) item: &'a Item,
    pub(super) project: Option<&'a Project>,
    pub(super) repository: &'a mut R,
}

impl<'a, R: Repository> Reader<'a, R> {
    /// Reads the item of `board` that the phone knows as `id`.
    pub(super) fn of(
        board: &'a Board,
        id: &str,
        repository: &'a mut R,
    ) -> Result<Self, api::Error> {
        let item = listed(board, id)?;
        let project = board
            .projects
            .iter()
            .find(|project| project.repository == item.project);
        Ok(Self {
            item,
            project,
            repository,
        })
    }

    /// A checkout to run Git and gh in: the item's own, else its project's.
    pub(super) fn checkout(&self) -> Result<std::path::PathBuf, api::Error> {
        self.item
            .worktree
            .as_ref()
            .map(|worktree| worktree.path.clone())
            .or_else(|| self.project.and_then(|project| project.root.clone()))
            .ok_or_else(|| unavailable("The project has no folder on the computer to read."))
    }

    fn review(&mut self, operation: ReviewOperation) -> Result<ReviewAnswer, api::Error> {
        let request = RepositoryRequest::Review {
            worktree: self.checkout()?,
            operation,
        };
        self.repository
            .ask(request)?
            .into_review()
            .map_err(unexpected)?
            .map_err(|failure| {
                let reason = failure.into_repository().to_string();
                unavailable(&unreachable_github(&reason).unwrap_or(reason))
            })
    }

    fn pull_request(&mut self) -> Result<Box<PullRequest>, api::Error> {
        let key = pull_request_key(self.item)?;
        match self.review(ReviewOperation::PullRequest(key))? {
            ReviewAnswer::PullRequest(pull_request) => Ok(pull_request),
            _ => Err(unavailable("GitHub's answer isn't a pull request.")),
        }
    }

    fn changes(&mut self, range: Option<Range>) -> Result<api::WorkChanges, api::Error> {
        let committed = match range {
            Some(range) => {
                // The commits here that the pull request lacks are what the
                // agent did last.
                let newer = self.head().filter(|_| unpushed(self.item));
                let head = newer.as_ref().unwrap_or(&range.head);
                match self.range(object(&range.base), object(head))? {
                    Some(range) => Some(range),
                    // The branch may never have been on this computer.
                    None if self.item.pull_request.is_some() => Some(self.fetched_range(newer)?),
                    None => {
                        return Err(not_found("The computer no longer has these commits."));
                    }
                }
            }
            None => self.own_range()?,
        };
        let uncommitted = match &self.item.worktree {
            Some(_) => uncommitted_files(&self.changed_paths()?),
            None => Vec::new(),
        };
        Ok(work_changes(committed, uncommitted))
    }

    /// The commit the item's branch or checkout is at, when it is here.
    fn head(&self) -> Option<Oid> {
        Oid::parse_object(self.item.head.as_ref()?.oid.as_str()).ok()
    }

    pub(super) fn range(
        &mut self,
        base: HistoryRevision,
        head: HistoryRevision,
    ) -> Result<Option<WorkRange>, api::Error> {
        let worktree = self.checkout()?;
        self.repository
            .ask(RepositoryRequest::WorkRange {
                worktree,
                base,
                head,
            })?
            .into_work_range()
            .map_err(unexpected)
    }

    /// What the item's commits here add to the project's default branch, as
    /// its remote last had it or, without one, as it is here.
    fn own_range(&mut self) -> Result<Option<WorkRange>, api::Error> {
        let Some(head) = self.head() else {
            // A checkout without a commit yet has only what isn't committed.
            if self.item.worktree.is_some() {
                return Ok(None);
            }
            return Err(unavailable("This branch's commits aren't on the computer."));
        };
        self.range_from_base(&head)
    }

    /// What `head` adds to the project's default branch.
    pub(super) fn range_from_base(&mut self, head: &Oid) -> Result<Option<WorkRange>, api::Error> {
        let Some(base) = self.project.and_then(|project| project.base.clone()) else {
            return Ok(None);
        };
        for prefix in ["refs/remotes/", "refs/heads/"] {
            let Ok(name) = ValidatedRefName::parse(format!("{prefix}{base}")) else {
                continue;
            };
            let base = HistoryRevision::Reference { name };
            if let Some(range) = self.range(base, object(head))? {
                return Ok(Some(range));
            }
        }
        Ok(None)
    }

    /// The pull request's commits, fetched as the desktop's review fetches
    /// them: into refs of its own, leaving every branch and checkout alone.
    /// They end at `newer` instead when the computer has that beyond them.
    fn fetched_range(&mut self, newer: Option<Oid>) -> Result<WorkRange, api::Error> {
        let repository = pull_request_key(self.item)?.repository;
        let pull_request = self.pull_request()?;
        let remote = match self.review(ReviewOperation::MatchRemote(repository))? {
            ReviewAnswer::MatchedRemote(Some(remote)) => remote,
            _ => {
                return Err(unavailable(
                    "The project has no remote for this pull request's repository.",
                ));
            }
        };
        let unnamed = |_| unavailable("GitHub's answer doesn't name the pull request's commits.");
        let fetch = ReviewOperation::FetchRange(PullRequestFetch {
            remote,
            number: pull_request.number,
            base_branch: ValidatedBranchName::parse(pull_request.base_ref_name.as_str())
                .map_err(|_| unavailable("GitHub's answer names no base branch."))?,
            base: pull_request
                .base_ref_oid
                .as_deref()
                .map(Oid::parse_object)
                .transpose()
                .map_err(unnamed)?,
            head: Oid::parse_object(pull_request.head_ref_oid.as_str()).map_err(unnamed)?,
        });
        let fetched = match self.review(fetch)? {
            ReviewAnswer::Range(range) => range,
            _ => return Err(unavailable("The pull request's commits weren't fetched.")),
        };
        let head = newer.unwrap_or(fetched.head);
        self.range(object(&fetched.base_tip), object(&head))?
            .ok_or_else(|| unavailable("The computer doesn't have the commits it just fetched."))
    }

    /// What is changed in the item's checkout and not committed.
    fn changed_paths(&mut self) -> Result<Vec<ChangedPath>, api::Error> {
        Ok(self.snapshot()?.status.entries)
    }

    /// The item's checkout as it is now.
    pub(super) fn snapshot(&mut self) -> Result<RepositorySnapshot, api::Error> {
        let worktree = self.checkout()?;
        let read = self
            .repository
            .ask(RepositoryRequest::Snapshot {
                worktree,
                options: SnapshotOptions {
                    untracked_changes: true,
                    untracked_files: false,
                },
                previous: None,
                files: false,
                ignored: false,
            })?
            .into_snapshot()
            .map_err(unexpected)?;
        match read {
            // The phone commits everything, and would leave these out.
            SnapshotRead::Changed { snapshot, .. } if snapshot.status.untracked_overflow => {
                Err(unavailable(
                    "This worktree has too many untracked files to list. Go on at the computer.",
                ))
            }
            SnapshotRead::Changed { snapshot, .. } => Ok(*snapshot),
            SnapshotRead::Unchanged => Err(unavailable("The worktree wasn't read.")),
        }
    }

    fn diff(
        &mut self,
        basis: DiffBasis,
        path: RepoPath,
        old_path: Option<RepoPath>,
    ) -> Result<DiffContent, api::Error> {
        let worktree = self.checkout()?;
        self.repository
            .ask(RepositoryRequest::Diff(DiffRequest {
                worktree,
                basis,
                path,
                old_path,
            }))?
            .into_diff()
            .map_err(unexpected)
    }

    /// What the commits of `range` made of the file.
    fn committed(
        &mut self,
        path: &str,
        from: Option<&str>,
        range: Range,
    ) -> Result<Sides, api::Error> {
        let lossy = |name: &str| name.contains(char::REPLACEMENT_CHARACTER);
        let (path, from) = if lossy(path) || from.is_some_and(lossy) {
            self.listed(path, from, &range)?
        } else {
            let named = |path| {
                RepoPath::parse(path).map_err(|_| bad_request("Name the file as it is listed."))
            };
            (named(path)?, from.map(named).transpose()?)
        };
        let basis = DiffBasis::CommitToParent {
            oid: range.head,
            parent: Some(range.base),
        };
        self.diff(basis, path, from).map(Sides::from)
    }

    /// The file the commits of `range` changed that the phone lists as
    /// `path`, renamed from `from`: a name that isn't UTF-8 is listed with
    /// what stands in for the rest, which Git knows no file by.
    fn listed(
        &mut self,
        path: &str,
        from: Option<&str>,
        range: &Range,
    ) -> Result<(RepoPath, Option<RepoPath>), api::Error> {
        let mut listed = self
            .range(object(&range.base), object(&range.head))?
            .into_iter()
            .flat_map(|range| range.entries)
            .filter(|entry| {
                entry.path.display() == path
                    && renamed_from(entry.kind, entry.old_path.as_ref()).as_deref() == from
            });
        match (listed.next(), listed.next()) {
            (Some(entry), None) => Ok((entry.path, entry.old_path.filter(|_| from.is_some()))),
            (Some(_), Some(_)) => Err(unavailable(
                "More than one changed file is listed by this name. Read it on the computer.",
            )),
            (None, _) => Err(not_found("These commits don't change this file.")),
        }
    }

    /// What is uncommitted in the file, staged or not, as one change.
    fn uncommitted(&mut self, path: &str) -> Result<Sides, api::Error> {
        let listed: Vec<_> = self
            .changed_paths()?
            .into_iter()
            .filter(|entry| entry.path.display() == path)
            .collect();
        let staged = listed.iter().find(|entry| entry.area == ChangeArea::Staged);
        let rest = listed.iter().find(|entry| entry.area != ChangeArea::Staged);
        let before = staged
            .map(|entry| {
                self.diff(
                    DiffBasis::HeadToIndex,
                    entry.path.clone(),
                    entry.old_path.clone(),
                )
            })
            .transpose()?
            .map(Sides::from);
        let after = rest
            .map(|entry| self.diff(DiffBasis::IndexToWorktree, entry.path.clone(), None))
            .transpose()?
            .map(Sides::from);
        match (before, after) {
            (Some(staged), Some(rest)) => Ok(Sides {
                old: staged.old,
                new: rest.new,
            }),
            (Some(sides), None) | (None, Some(sides)) => Ok(sides),
            (None, None) => Err(not_found("The file has no uncommitted changes any more.")),
        }
    }
}

pub(super) fn object(oid: &Oid) -> HistoryRevision {
    HistoryRevision::Object { oid: oid.clone() }
}

fn page(pull_request: &PullRequest) -> api::PullRequestPage {
    let range = pull_request
        .base_ref_oid
        .as_deref()
        .and_then(|base| Oid::parse_object(base).ok())
        .zip(Oid::parse_object(pull_request.head_ref_oid.as_str()).ok())
        .map(|(base, head)| Range { base, head }.to_string());
    api::PullRequestPage {
        number: pull_request.number,
        url: pull_request.url.to_string(),
        title: pull_request.title.clone(),
        body: pull_request.body.clone().unwrap_or_default(),
        state: state(pull_request.work_state()),
        draft: pull_request.is_draft,
        conflicts: pull_request.merges_cleanly() == Some(false),
        review: pull_request.work_review().map(review),
        author: pull_request
            .author
            .as_ref()
            .map(|author| author.login.clone()),
        head: pull_request.head_ref_name.clone(),
        base: pull_request.base_ref_name.clone(),
        range,
        checks: pull_request
            .work_checks()
            .into_iter()
            .map(|check| api::Check {
                name: check.name,
                workflow: Some(check.workflow).filter(|workflow| !workflow.is_empty()),
                state: match check.state {
                    CheckState::Failed => api::CheckState::Failed,
                    CheckState::Pending => api::CheckState::Pending,
                    CheckState::Passed => api::CheckState::Passed,
                    CheckState::Cancelled => api::CheckState::Cancelled,
                    CheckState::Skipped => api::CheckState::Skipped,
                },
                url: Some(check.url),
            })
            .collect(),
    }
}

/// The answer to a read of an item's changes, held to [`MAX_FILES`].
fn work_changes(
    committed: Option<WorkRange>,
    mut uncommitted: Vec<api::FileChange>,
) -> api::WorkChanges {
    let mut changes = api::WorkChanges::default();
    if let Some(committed) = committed {
        changes.range = Some(
            Range {
                base: committed.merge_base,
                head: committed.head,
            }
            .to_string(),
        );
        changes.more_commits = committed.more_commits;
        changes.commits = committed.commits.into_iter().map(work_commit).collect();
        changes.files = committed
            .entries
            .into_iter()
            .map(|entry| api::FileChange {
                path: entry.path.display().into_owned(),
                change: change_kind(entry.kind),
                from: renamed_from(entry.kind, entry.old_path.as_ref()),
                added_lines: entry.added_lines.unwrap_or(0),
                removed_lines: entry.removed_lines.unwrap_or(0),
                preview: Vec::new(),
            })
            .collect();
    }
    let count = |files: usize| u32::try_from(files).unwrap_or(u32::MAX);
    let listed = changes.files.len() + uncommitted.len();
    let more_uncommitted = uncommitted.len().saturating_sub(MAX_FILES);
    // What is only in the checkout exists nowhere else, so it is kept first.
    uncommitted.truncate(MAX_FILES);
    changes.files.truncate(MAX_FILES - uncommitted.len());
    changes.uncommitted = uncommitted;
    let left = listed - changes.files.len() - changes.uncommitted.len();
    changes.more_files = count(left);
    changes.more_uncommitted = (left > 0).then(|| count(more_uncommitted));
    changes
}

pub(super) fn work_commit(commit: CommitSummary) -> api::WorkCommit {
    api::WorkCommit {
        id: commit.oid.to_string(),
        subject: commit.subject,
        body: clipped(commit.body, MAX_MESSAGE_BYTES),
        author: commit.author.name,
        at: u64::try_from(commit.committer.timestamp)
            .unwrap_or(0)
            .saturating_mul(1000),
    }
}

/// The uncommitted changes as one per file, by path: Git reports a file that
/// is staged and has changed since once for each.
pub(super) fn uncommitted_files(entries: &[ChangedPath]) -> Vec<api::FileChange> {
    let mut files: BTreeMap<&RepoPath, api::FileChange> = BTreeMap::new();
    // The staged change is the earlier of the two.
    let (staged, rest): (Vec<_>, Vec<_>) = entries
        .iter()
        .partition(|entry| entry.area == ChangeArea::Staged);
    for entry in staged.into_iter().chain(rest) {
        let change = change_kind(entry.kind);
        let (added, removed) = (
            entry.added_lines.unwrap_or(0),
            entry.removed_lines.unwrap_or(0),
        );
        files
            .entry(&entry.path)
            .and_modify(|file| {
                file.change = match (file.change, change) {
                    (earlier @ (api::ChangeKind::Added | api::ChangeKind::Renamed), later)
                        if later != api::ChangeKind::Deleted =>
                    {
                        earlier
                    }
                    (api::ChangeKind::Deleted, api::ChangeKind::Added) => api::ChangeKind::Updated,
                    (_, later) => later,
                };
                file.added_lines += added;
                file.removed_lines += removed;
            })
            .or_insert_with(|| api::FileChange {
                path: entry.path.display().into_owned(),
                change,
                from: renamed_from(entry.kind, entry.old_path.as_ref()),
                added_lines: added,
                removed_lines: removed,
                preview: Vec::new(),
            });
    }
    files.into_values().collect()
}

fn change_kind(kind: ChangeKind) -> api::ChangeKind {
    match kind {
        ChangeKind::Added | ChangeKind::Copied | ChangeKind::Untracked => api::ChangeKind::Added,
        ChangeKind::Deleted => api::ChangeKind::Deleted,
        ChangeKind::Renamed => api::ChangeKind::Renamed,
        ChangeKind::Modified
        | ChangeKind::TypeChanged
        | ChangeKind::Ignored
        | ChangeKind::Unmerged
        | ChangeKind::Unknown(_) => api::ChangeKind::Updated,
    }
}

/// The name a file had before the change; a copy's source is still there.
fn renamed_from(kind: ChangeKind, old_path: Option<&RepoPath>) -> Option<String> {
    (kind == ChangeKind::Renamed)
        .then(|| Some(old_path?.display().into_owned()))
        .flatten()
}

/// `text` within `limit` bytes, with an ellipsis where it was cut.
fn clipped(mut text: String, limit: usize) -> String {
    if text.len() > limit {
        text.truncate(text.floor_char_boundary(limit));
        text.push('\u{2026}');
    }
    text
}

/// A file before and after a change.
struct Sides {
    old: DiffSide,
    new: DiffSide,
}

impl From<DiffContent> for Sides {
    fn from(content: DiffContent) -> Self {
        match content {
            DiffContent::Comparison { old, new, .. } => Self { old, new },
            // With conflicts to resolve, the checkout's file is a change to
            // the branch's own, markers and all.
            DiffContent::Unmerged { ours, worktree, .. } => Self {
                old: ours,
                new: worktree,
            },
        }
    }
}

impl Sides {
    /// The change as a unified diff, or why it can't be shown as one.
    fn patch(&self) -> Result<String, String> {
        let (old, new) = (side_text(&self.old)?, side_text(&self.new)?);
        let bytes = old.len() + new.len();
        if bytes > MAX_COMPARED_BYTES {
            return Err("This file is too large to show on the phone.".into());
        }
        let patch = unified(&old, &new, "", MAX_COMPARED_BYTES);
        if patch.is_empty() {
            return Err(match (&self.old, &self.new) {
                (DiffSide::Absent, DiffSide::Absent) => "This file is no longer there.".into(),
                (DiffSide::Absent, _) | (_, DiffSide::Absent) => "This file is empty.".into(),
                _ => "No line of this file changed.".into(),
            });
        }
        Ok(patch)
    }
}

/// A side as the lines Git compares, or why it has none.
fn side_text(side: &DiffSide) -> Result<String, String> {
    match side {
        DiffSide::Absent => Ok(String::new()),
        DiffSide::Text { text, .. } => Ok(text.clone()),
        DiffSide::Submodule { oid: Some(oid) } => Ok(format!("Subproject commit {oid}\n")),
        DiffSide::Submodule { oid: None } => Ok("Subproject\n".into()),
        DiffSide::Symlink { target } => Ok(format!("{}\n", target.display())),
        DiffSide::Binary { .. } | DiffSide::InvalidUtf8 { .. } => {
            Err("This file isn't text.".into())
        }
        DiffSide::Oversize { .. } => Err("This file is too large to show on the phone.".into()),
        DiffSide::NotRegularFile => Err("This isn't a regular file.".into()),
        DiffSide::Unreadable { reason } => Err(format!("The file can't be read: {reason}")),
    }
}

/// The page of the change's patch that `cursor` continues, cut between lines
/// where one ends within it.
fn patch_page(sides: Sides, cursor: Option<Cursor>) -> Result<api::DetailPage, api::Error> {
    let patch = match sides.patch() {
        Ok(patch) => patch,
        Err(_) if cursor.is_some() => return Err(changed_meanwhile()),
        Err(text) => {
            return Ok(api::DetailPage {
                body: api::DetailBody::Note { text },
                next: None,
            });
        }
    };
    let digest = hex(&Sha256::digest(&patch)[..8]);
    let offset = match cursor {
        Some(cursor) if cursor.patch == digest => cursor.offset,
        Some(_) => return Err(changed_meanwhile()),
        None => 0,
    };
    let rest = patch.get(offset..).ok_or_else(changed_meanwhile)?;
    let end = rest.floor_char_boundary(PATCH_PAGE_BYTES);
    let end = match rest[..end].rfind('\n') {
        Some(line) if end < rest.len() => line + 1,
        _ => end,
    };
    let next = offset + end;
    Ok(api::DetailPage {
        body: api::DetailBody::Diff {
            patches: vec![api::DiffPart {
                item: String::new(),
                text: rest[..end].to_owned(),
                offset,
            }],
        },
        next: (next < patch.len()).then(|| format!("{digest}:{next}")),
    })
}

#[cfg(test)]
#[path = "board_tests.rs"]
pub(super) mod tests;
