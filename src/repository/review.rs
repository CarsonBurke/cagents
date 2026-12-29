//! A pull request review's Git and GitHub work as typed values, so a device
//! window can ask the device for it.
//!
//! A review reads and fetches through two interfaces: [`GitHubReviewApi`]
//! for the forge and [`PullRequestGit`] for the checkout. In a window on this
//! computer they are [`crate::github::GitHubService`] and
//! [`RepositoryService`]. In a device window each call is sent to the device
//! as a [`ReviewOperation`] and answered by the device's daemon with those
//! same services, which build every command themselves. The window sends
//! only values (a pull request number, a node id, a path, a comment's body),
//! which the daemon checks before using. An operation must name the GitHub
//! repository the checkout's own remotes name, which confines what a review
//! reads to that repository. A change, though, acts on GitHub's global node
//! id (a pull request's, a thread's, a comment's), so it can reach anything
//! the device's gh account may change, as the same change from a window on
//! the device would.

use super::*;
use crate::chat_pictures::{CommittedPicture, Unread};
use crate::github::polling::RateLimit;
use crate::github::{
    AddReviewThreadRequest, FailedStep, GitHubError, GitHubReviewApi, IssueDetail, IssuePage,
    ListPullRequestsRequest, PendingReview, PullRequest, PullRequestActivity, PullRequestComment,
    PullRequestConversation, PullRequestFilePage, PullRequestFiles, PullRequestPage,
    PullRequestReviewThread, ReplyToThreadRequest, ReviewContext, ReviewMutationOutcome,
    ReviewRefresh, SubmitReviewRequest, SubmittedReview, review_requests,
};
use crate::github_identity::{GitHubRepoKey, PullRequestKey};

/// The Git a pull request review reads its checkout with: the review's
/// remotes, the fetched range and its files, a file's comparison, and the
/// cleanup of ranges no longer reviewed.
pub trait PullRequestGit: Send + Sync {
    fn remotes(
        &self,
        worktree: &Path,
        cancellation: &CancellationToken,
    ) -> Result<Vec<RemoteRecord>, RepositoryError>;

    /// Find the checkout's fetch remote for this GitHub repository.
    fn matching_remote(
        &self,
        worktree: &Path,
        repository: &GitHubRepoKey,
        cancellation: &CancellationToken,
    ) -> Result<Option<String>, RepositoryError>;

    /// The pull request's ends, which the forge has just named, fetched if
    /// the repository lacks them. The range's `base_tip` is the fetch's `base`
    /// whenever it names one.
    fn fetch_pull_request_range(
        &self,
        worktree: &Path,
        fetch: &PullRequestFetch,
        cancellation: &CancellationToken,
    ) -> Result<PullRequestRange, RepositoryError>;

    fn range_diff_entries(
        &self,
        worktree: &Path,
        old: &Oid,
        new: &Oid,
        cancellation: &CancellationToken,
    ) -> Result<Vec<DiffEntry>, RepositoryError>;

    fn diff(
        &self,
        request: &DiffRequest,
        cancellation: &CancellationToken,
    ) -> Result<DiffContent, RepositoryError>;

    /// Deletes the fetched ranges of every pull request not in `retain`,
    /// returning the numbers it deleted.
    fn prune_pull_request_refs(
        &self,
        worktree: &Path,
        retain: &[u64],
        cancellation: &CancellationToken,
    ) -> Result<Vec<u64>, RepositoryError>;
}

/// How long a review on this computer lets its fetch run. A large repository
/// takes longer than most commands may, and a fetch that is cut short starts
/// over. The review pane gives up on the whole read after five minutes.
const REVIEW_FETCH_LIMIT: Duration = Duration::from_secs(4 * 60);

impl<E: ProcessExecutor> PullRequestGit for RepositoryService<E> {
    fn remotes(
        &self,
        worktree: &Path,
        cancellation: &CancellationToken,
    ) -> Result<Vec<RemoteRecord>, RepositoryError> {
        RepositoryService::remotes(self, worktree, cancellation)
    }

    fn matching_remote(
        &self,
        worktree: &Path,
        repository: &GitHubRepoKey,
        cancellation: &CancellationToken,
    ) -> Result<Option<String>, RepositoryError> {
        match_review_remote(self, worktree, repository, cancellation)
            .map_err(ReviewFailure::into_repository)
    }

    fn fetch_pull_request_range(
        &self,
        worktree: &Path,
        fetch: &PullRequestFetch,
        cancellation: &CancellationToken,
    ) -> Result<PullRequestRange, RepositoryError> {
        if let Some(range) = self.pull_request_range_here(worktree, fetch, cancellation) {
            return Ok(range);
        }
        self.fetch_pull_request_range_within(
            worktree,
            fetch,
            Some(REVIEW_FETCH_LIMIT),
            cancellation,
        )
    }

    fn range_diff_entries(
        &self,
        worktree: &Path,
        old: &Oid,
        new: &Oid,
        cancellation: &CancellationToken,
    ) -> Result<Vec<DiffEntry>, RepositoryError> {
        RepositoryService::range_diff_entries(self, worktree, old, new, cancellation)
    }

    fn diff(
        &self,
        request: &DiffRequest,
        cancellation: &CancellationToken,
    ) -> Result<DiffContent, RepositoryError> {
        RepositoryService::diff(self, request, cancellation)
    }

    fn prune_pull_request_refs(
        &self,
        worktree: &Path,
        retain: &[u64],
        cancellation: &CancellationToken,
    ) -> Result<Vec<u64>, RepositoryError> {
        RepositoryService::prune_pull_request_refs(
            self,
            worktree,
            |number| retain.contains(&number),
            cancellation,
        )
    }
}

/// One call a review makes of [`PullRequestGit`] or [`GitHubReviewApi`], as
/// a device answers it in the checkout the request names. A file's
/// comparison is not here: it is [`RepositoryRequest::Diff`], as for any
/// device worktree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReviewOperation {
    Remotes,
    FetchRange(PullRequestFetch),
    RangeEntries {
        old: Oid,
        new: Oid,
    },
    PruneRefs {
        retain: Vec<u64>,
    },
    Context(PullRequestKey),
    Refresh(PullRequestKey),
    MergeBase {
        key: PullRequestKey,
        base: String,
        head: String,
    },
    FilePage {
        key: PullRequestKey,
        cursor: Option<String>,
    },
    Files(PullRequestKey),
    Conversation(PullRequestKey),
    PullRequest(PullRequestKey),
    ListPullRequests(ListPullRequestsRequest),
    SearchPullRequests {
        repository: GitHubRepoKey,
        query: String,
        cursor: Option<String>,
    },
    PullRequestPage {
        repository: GitHubRepoKey,
        cursor: Option<String>,
    },
    ReviewRequestPage {
        repository: GitHubRepoKey,
        cursor: Option<String>,
    },
    ReviewRequestHistoryPage {
        key: PullRequestKey,
        before: Option<String>,
    },
    StartReview {
        repository: GitHubRepoKey,
        pull_request_id: String,
        commit_oid: String,
    },
    AddThread {
        repository: GitHubRepoKey,
        request: AddReviewThreadRequest,
    },
    AddSingleThread {
        key: PullRequestKey,
        commit: String,
        request: AddReviewThreadRequest,
    },
    Reply {
        repository: GitHubRepoKey,
        request: ReplyToThreadRequest,
    },
    UpdateComment {
        repository: GitHubRepoKey,
        comment_id: String,
        body: String,
    },
    DeleteComment {
        repository: GitHubRepoKey,
        comment_id: String,
    },
    Submit {
        repository: GitHubRepoKey,
        request: SubmitReviewRequest,
    },
    Discard {
        repository: GitHubRepoKey,
        review_id: String,
    },
    ResolveThread {
        repository: GitHubRepoKey,
        thread_id: String,
        resolved: bool,
    },
    SetFileViewed {
        repository: GitHubRepoKey,
        pull_request_id: String,
        path: String,
        viewed: bool,
    },
    SetFilesViewed {
        repository: GitHubRepoKey,
        pull_request_id: String,
        paths: Vec<String>,
        viewed: bool,
    },
    MatchRemote(GitHubRepoKey),
    /// A comment on the pull request itself, outside any review. Appended.
    AddComment {
        repository: GitHubRepoKey,
        pull_request_id: String,
        body: String,
    },
    /// A picture a pull request's text shows, from the commit it names in the
    /// checkout's repository. Appended.
    Picture(CommittedPicture),
    /// Its conversation, checks and links. Appended.
    Activity(PullRequestKey),
    /// Why an Actions job failed. Appended.
    FailedLog {
        repository: GitHubRepoKey,
        job: u64,
    },
    /// Has the failed jobs of an Actions run run again. Appended.
    RerunFailedJobs {
        repository: GitHubRepoKey,
        run: u64,
    },
    /// The repository's open or closed issues. Appended.
    IssuePage {
        repository: GitHubRepoKey,
        open: bool,
        search: String,
        cursor: Option<String>,
    },
    /// One issue with its conversation. Appended.
    Issue(PullRequestKey),
    /// Closes or reopens an issue. Appended.
    SetIssueState {
        repository: GitHubRepoKey,
        issue_id: String,
        state: crate::work::IssueState,
    },
}

/// A picture's file, as base64 text in JSON.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PictureBytes(#[serde(with = "super::editor_file::base64_bytes")] pub Vec<u8>);

/// What a [`ReviewOperation`] returned.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReviewAnswer {
    Remotes(Vec<RemoteRecord>),
    Range(PullRequestRange),
    Entries(Vec<DiffEntry>),
    Pruned(Vec<u64>),
    Context(ReviewContext),
    Refresh(Box<ReviewRefresh>),
    MergeBase(String),
    FilePage(PullRequestFilePage),
    Files(PullRequestFiles),
    Conversation(PullRequestConversation),
    PullRequest(Box<PullRequest>),
    PullRequests(Vec<PullRequest>),
    PullRequestPage(PullRequestPage),
    ReviewRequestPage(review_requests::Page),
    ReviewRequestHistoryPage(review_requests::HistoryPage),
    Started(ReviewMutationOutcome<PendingReview>),
    Thread(ReviewMutationOutcome<PullRequestReviewThread>),
    Comment(ReviewMutationOutcome<PullRequestComment>),
    Submitted(ReviewMutationOutcome<SubmittedReview>),
    Done(ReviewMutationOutcome<()>),
    Viewed(Vec<(String, Result<ReviewMutationOutcome<()>, ReviewFailure>)>),
    MatchedRemote(Option<String>),
    /// Appended.
    Picture(Result<PictureBytes, Unread>),
    /// Appended.
    Activity(Box<PullRequestActivity>),
    /// Appended.
    FailedLog(Vec<FailedStep>),
    /// Appended.
    IssuePage(IssuePage),
    /// `None` where the number is a pull request's. Appended.
    Issue(Option<Box<IssueDetail>>),
}

/// Why a [`ReviewOperation`] has no answer, keeping what the review tells
/// apart: whether it reached GitHub, a rate limit, a moved head.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReviewFailure {
    /// Never run: a value the device won't use, a repository the checkout
    /// doesn't name, or a device too old to answer. Said in full.
    Refused(String),
    RateLimited(RateLimit),
    /// gh or Git failed as a process, as the review sees one locally.
    Process(ProcessFailure),
    HeadMoved {
        expected: Oid,
        actual: Oid,
    },
    /// Anything else, which may have reached GitHub.
    Failed(String),
}

/// The longest cursor or search a review sends.
const MAX_CURSOR_BYTES: usize = 1024;
/// The most pull requests one request names, as retained or listed.
const MAX_NUMBERS: usize = 10_000;
/// The most pull requests one list asks for: the most the application lists.
const MAX_LISTED: u16 = crate::github::SIDEBAR_PULL_REQUEST_LIMIT;
/// The most files one viewed change marks, as one batch does.
const MAX_VIEWED_PATHS: usize = crate::github::VIEWED_BATCH_SIZE;
/// The largest picture a device sends: as much as one part of a file, which
/// stays well inside one device reply.
const MAX_PICTURE_BYTES: usize = super::editor_file::FILE_PART_BYTES;

fn refused(reason: impl std::fmt::Display) -> ReviewFailure {
    ReviewFailure::Refused(format!(
        "The device runs only what a pull request review needs, and refused this request: {reason}."
    ))
}

fn text(field: &str, value: &str, limit: usize) -> Result<(), ReviewFailure> {
    if value.is_empty()
        || value.len() > limit
        || value.chars().any(|character| character.is_control())
    {
        return Err(refused(format_args!("its {field} isn't one GitHub gave")));
    }
    Ok(())
}

fn cursor(value: Option<&str>) -> Result<(), ReviewFailure> {
    value.map_or(Ok(()), |value| text("cursor", value, MAX_CURSOR_BYTES))
}

fn github(
    result: Result<(), crate::github_identity::GitHubValidationError>,
) -> Result<(), ReviewFailure> {
    result.map_err(refused)
}

impl ReviewOperation {
    /// The GitHub repository it reads or changes, which the checkout's
    /// remotes must name; none for its Git.
    pub fn repository(&self) -> Option<&GitHubRepoKey> {
        match self {
            Self::Remotes
            | Self::FetchRange(_)
            | Self::RangeEntries { .. }
            | Self::PruneRefs { .. }
            | Self::Picture(_) => None,
            Self::Context(key)
            | Self::Refresh(key)
            | Self::Files(key)
            | Self::Conversation(key)
            | Self::Activity(key)
            | Self::Issue(key)
            | Self::PullRequest(key)
            | Self::MergeBase { key, .. }
            | Self::FilePage { key, .. }
            | Self::ReviewRequestHistoryPage { key, .. }
            | Self::AddSingleThread { key, .. } => Some(&key.repository),
            Self::ListPullRequests(request) => Some(&request.repository),
            Self::MatchRemote(repository) => Some(repository),
            Self::SearchPullRequests { repository, .. }
            | Self::PullRequestPage { repository, .. }
            | Self::ReviewRequestPage { repository, .. }
            | Self::StartReview { repository, .. }
            | Self::AddThread { repository, .. }
            | Self::Reply { repository, .. }
            | Self::UpdateComment { repository, .. }
            | Self::AddComment { repository, .. }
            | Self::DeleteComment { repository, .. }
            | Self::Submit { repository, .. }
            | Self::Discard { repository, .. }
            | Self::ResolveThread { repository, .. }
            | Self::SetFileViewed { repository, .. }
            | Self::SetFilesViewed { repository, .. }
            | Self::FailedLog { repository, .. }
            | Self::RerunFailedJobs { repository, .. }
            | Self::IssuePage { repository, .. }
            | Self::SetIssueState { repository, .. } => Some(repository),
        }
    }

    /// Whether it changes the checkout: a fetch into, or a deletion of, the
    /// review's private refs. Its GitHub changes change only GitHub.
    pub fn mutates(&self) -> bool {
        matches!(self, Self::FetchRange(_) | Self::PruneRefs { .. })
    }

    /// Whether every value it carries is one a review sends. The services
    /// check them again; this refuses before anything runs.
    pub fn validate(&self) -> Result<(), ReviewFailure> {
        use crate::github::{
            validate_comment_body, validate_node_id, validate_review_oid, validate_review_path,
        };
        if let Some(repository) = self.repository() {
            github(repository.validate())?;
        }
        match self {
            Self::Remotes
            | Self::RangeEntries { .. }
            | Self::MatchRemote(_)
            | Self::FailedLog { .. }
            | Self::RerunFailedJobs { .. } => Ok(()),
            Self::FetchRange(PullRequestFetch { remote, number, .. }) => {
                // Only a remote's name, never a path or an option: Git takes
                // a bare name that isn't a configured remote as a path, so
                // `answer` also requires one the checkout configures.
                if remote.is_empty()
                    || remote.starts_with(['-', '.', '/', '~'])
                    || remote.contains([':', '\\'])
                    || remote.chars().any(char::is_control)
                {
                    return Err(refused("its remote isn't a remote's name"));
                }
                if *number == 0 {
                    return Err(refused("it names no pull request"));
                }
                Ok(())
            }
            Self::Picture(picture) => {
                if !picture.is_valid() {
                    return Err(refused("it names no picture at a commit"));
                }
                Ok(())
            }
            Self::PruneRefs { retain } => {
                if retain.len() > MAX_NUMBERS {
                    return Err(refused("it names too many pull requests"));
                }
                Ok(())
            }
            Self::Context(key)
            | Self::Refresh(key)
            | Self::Files(key)
            | Self::Conversation(key)
            | Self::Activity(key)
            | Self::Issue(key)
            | Self::PullRequest(key) => github(key.validate()),
            Self::MergeBase { key, base, head } => {
                github(key.validate())?;
                github(validate_review_oid(base))?;
                github(validate_review_oid(head))
            }
            Self::FilePage { key, cursor: page } => {
                github(key.validate())?;
                cursor(page.as_deref())
            }
            Self::ReviewRequestHistoryPage { key, before } => {
                github(key.validate())?;
                cursor(before.as_deref())
            }
            Self::ListPullRequests(request) => {
                if request.limit > MAX_LISTED {
                    return Err(refused("it lists too many pull requests"));
                }
                Ok(())
            }
            Self::SearchPullRequests {
                query,
                cursor: page,
                ..
            } => {
                text("search", query, MAX_CURSOR_BYTES)?;
                cursor(page.as_deref())
            }
            Self::IssuePage {
                search,
                cursor: page,
                ..
            } => {
                if !search.is_empty() {
                    text("search", search, MAX_CURSOR_BYTES)?;
                }
                cursor(page.as_deref())
            }
            Self::SetIssueState { issue_id, .. } => github(validate_node_id("issue_id", issue_id)),
            Self::PullRequestPage { cursor: page, .. }
            | Self::ReviewRequestPage { cursor: page, .. } => cursor(page.as_deref()),
            Self::StartReview {
                pull_request_id,
                commit_oid,
                ..
            } => {
                github(validate_node_id("pull_request_id", pull_request_id))?;
                github(validate_review_oid(commit_oid))
            }
            Self::AddThread { request, .. } => github(request.validate()),
            Self::AddSingleThread {
                key,
                commit,
                request,
            } => {
                github(key.validate())?;
                github(validate_review_oid(commit))?;
                github(request.validate())
            }
            Self::Reply { request, .. } => github(request.validate()),
            Self::UpdateComment {
                comment_id, body, ..
            } => {
                github(validate_node_id("comment_id", comment_id))?;
                github(validate_comment_body(body))
            }
            Self::AddComment {
                pull_request_id,
                body,
                ..
            } => {
                github(validate_node_id("pull_request_id", pull_request_id))?;
                github(validate_comment_body(body))
            }
            Self::DeleteComment { comment_id, .. } => {
                github(validate_node_id("comment_id", comment_id))
            }
            Self::Submit { request, .. } => github(request.validate()),
            Self::Discard { review_id, .. } => github(validate_node_id("review_id", review_id)),
            Self::ResolveThread { thread_id, .. } => {
                github(validate_node_id("thread_id", thread_id))
            }
            Self::SetFileViewed {
                pull_request_id,
                path,
                ..
            } => {
                github(validate_node_id("pull_request_id", pull_request_id))?;
                github(validate_review_path(path))
            }
            Self::SetFilesViewed {
                pull_request_id,
                paths,
                ..
            } => {
                github(validate_node_id("pull_request_id", pull_request_id))?;
                if paths.len() > MAX_VIEWED_PATHS {
                    return Err(refused("it marks too many files"));
                }
                paths
                    .iter()
                    .try_for_each(|path| github(validate_review_path(path)))
            }
        }
    }

    /// Answers it in `worktree`, a checkout the daemon resolved, with `git`
    /// and the gh beside it. Its values are checked first, and its GitHub
    /// repository against the checkout's remotes; every command is the one
    /// the services build.
    pub fn answer<E: ProcessExecutor>(
        self,
        git: &RepositoryService<E>,
        worktree: &Path,
        cancellation: &CancellationToken,
    ) -> Result<ReviewAnswer, ReviewFailure> {
        self.validate()?;
        let mut matched_remote = None;
        if let Some(repository) = self.repository() {
            matched_remote = match_review_remote(git, worktree, repository, cancellation)?;
            if matched_remote.is_none() && !matches!(self, Self::MatchRemote(_)) {
                return Err(refused(format_args!(
                    "none of the remotes of {} is {}. Add a remote to that checkout \
                     whose URL names the repository",
                    worktree.display(),
                    repository.gh_selector()
                )));
            }
        }
        if let Self::FetchRange(PullRequestFetch { remote, .. }) = &self {
            let remotes = git.remotes(worktree, cancellation)?;
            let configured = remotes.iter().any(|configured| {
                configured.name == *remote
                    && configured
                        .fetch_url
                        .as_deref()
                        .is_some_and(|url| !url.is_empty())
            });
            if !configured {
                return Err(refused(format_args!(
                    "{remote} isn't one of the checkout's remotes"
                )));
            }
        }
        let gh = git.github("gh");
        let api: &dyn GitHubReviewApi = &gh;
        let c = cancellation;
        Ok(match self {
            Self::Remotes => ReviewAnswer::Remotes(git.remotes(worktree, c)?),
            Self::MatchRemote(_) => ReviewAnswer::MatchedRemote(matched_remote),
            Self::FetchRange(fetch) => {
                ReviewAnswer::Range(match git.pull_request_range_here(worktree, &fetch, c) {
                    Some(range) => range,
                    None => git.fetch_pull_request_range(worktree, &fetch, c)?,
                })
            }
            Self::RangeEntries { old, new } => {
                ReviewAnswer::Entries(git.range_diff_entries(worktree, &old, &new, c)?)
            }
            Self::PruneRefs { retain } => ReviewAnswer::Pruned(git.prune_pull_request_refs(
                worktree,
                |number| retain.contains(&number),
                c,
            )?),
            Self::Picture(picture) => ReviewAnswer::Picture(
                picture
                    .read_with(git, worktree, MAX_PICTURE_BYTES, c)
                    .map(PictureBytes),
            ),
            Self::Context(key) => ReviewAnswer::Context(api.review_context(&key, c)?),
            Self::Refresh(key) => ReviewAnswer::Refresh(Box::new(api.review_refresh(&key, c)?)),
            Self::MergeBase { key, base, head } => {
                ReviewAnswer::MergeBase(api.review_merge_base(&key, &base, &head, c)?)
            }
            Self::FilePage { key, cursor } => {
                ReviewAnswer::FilePage(api.pull_request_file_page(&key, cursor.as_deref(), c)?)
            }
            Self::Files(key) => ReviewAnswer::Files(api.pull_request_files(&key, c)?),
            Self::Conversation(key) => ReviewAnswer::Conversation(api.conversation(&key, c)?),
            Self::Activity(key) => ReviewAnswer::Activity(Box::new(api.activity(&key, c)?)),
            Self::FailedLog { repository, job } => {
                ReviewAnswer::FailedLog(api.failed_log(&repository, job, c)?)
            }
            Self::IssuePage {
                repository,
                open,
                search,
                cursor,
            } => ReviewAnswer::IssuePage(api.issue_page(
                &repository,
                open,
                &search,
                cursor.as_deref(),
                c,
            )?),
            Self::Issue(key) => {
                ReviewAnswer::Issue(api.issue(&key.repository, key.number, c)?.map(Box::new))
            }
            Self::SetIssueState {
                repository,
                issue_id,
                state,
            } => ReviewAnswer::Done(api.set_issue_state(&repository, &issue_id, state, c)?),
            Self::RerunFailedJobs { repository, run } => {
                ReviewAnswer::Done(api.rerun_failed_jobs(&repository, run, c)?)
            }
            Self::PullRequest(key) => {
                ReviewAnswer::PullRequest(Box::new(api.pull_request(&key, c)?))
            }
            Self::ListPullRequests(request) => {
                ReviewAnswer::PullRequests(api.list_pull_requests(&request, c)?)
            }
            Self::SearchPullRequests {
                repository,
                query,
                cursor,
            } => ReviewAnswer::PullRequestPage(api.search_pull_requests(
                &repository,
                &query,
                cursor.as_deref(),
                c,
            )?),
            Self::PullRequestPage { repository, cursor } => ReviewAnswer::PullRequestPage(
                api.pull_request_page(&repository, cursor.as_deref(), c)?,
            ),
            Self::ReviewRequestPage { repository, cursor } => ReviewAnswer::ReviewRequestPage(
                api.review_request_page(&repository, cursor.as_deref(), c)?,
            ),
            Self::ReviewRequestHistoryPage { key, before } => {
                ReviewAnswer::ReviewRequestHistoryPage(api.review_request_history_page(
                    &key,
                    before.as_deref(),
                    c,
                )?)
            }
            Self::StartReview {
                repository,
                pull_request_id,
                commit_oid,
            } => ReviewAnswer::Started(api.start_review(
                &repository,
                &pull_request_id,
                &commit_oid,
                c,
            )?),
            Self::AddThread {
                repository,
                request,
            } => ReviewAnswer::Thread(api.add_review_thread(&repository, &request, c)?),
            Self::AddSingleThread {
                key,
                commit,
                request,
            } => ReviewAnswer::Done(api.add_single_review_thread(&key, &commit, &request, c)?),
            Self::Reply {
                repository,
                request,
            } => ReviewAnswer::Comment(api.reply_to_thread(&repository, &request, c)?),
            Self::UpdateComment {
                repository,
                comment_id,
                body,
            } => ReviewAnswer::Comment(api.update_comment(&repository, &comment_id, &body, c)?),
            Self::AddComment {
                repository,
                pull_request_id,
                body,
            } => ReviewAnswer::Done(api.add_comment(&repository, &pull_request_id, &body, c)?),
            Self::DeleteComment {
                repository,
                comment_id,
            } => ReviewAnswer::Done(api.delete_comment(&repository, &comment_id, c)?),
            Self::Submit {
                repository,
                request,
            } => ReviewAnswer::Submitted(api.submit_review(&repository, &request, c)?),
            Self::Discard {
                repository,
                review_id,
            } => ReviewAnswer::Done(api.discard_review(&repository, &review_id, c)?),
            Self::ResolveThread {
                repository,
                thread_id,
                resolved,
            } => {
                ReviewAnswer::Done(api.set_thread_resolved(&repository, &thread_id, resolved, c)?)
            }
            Self::SetFileViewed {
                repository,
                pull_request_id,
                path,
                viewed,
            } => ReviewAnswer::Done(api.set_file_viewed(
                &repository,
                &pull_request_id,
                &path,
                viewed,
                c,
            )?),
            Self::SetFilesViewed {
                repository,
                pull_request_id,
                paths,
                viewed,
            } => ReviewAnswer::Viewed(
                api.set_files_viewed(&repository, &pull_request_id, &paths, viewed, c)
                    .into_iter()
                    .map(|(path, outcome)| (path, outcome.map_err(ReviewFailure::from)))
                    .collect(),
            ),
        })
    }
}

/// Failures here are from reading the checkout or resolving its identity.
fn match_review_remote<E: ProcessExecutor>(
    git: &RepositoryService<E>,
    worktree: &Path,
    repository: &GitHubRepoKey,
    cancellation: &CancellationToken,
) -> Result<Option<String>, ReviewFailure> {
    let remotes = git
        .remotes(worktree, cancellation)
        .map_err(|error| ReviewFailure::Refused(error.to_string()))?;
    git.github("gh")
        .matching_review_remote(worktree, &remotes, repository, cancellation)
        .map_err(|error| match error.rate_limit() {
            Some(limit) => ReviewFailure::RateLimited(limit),
            None => ReviewFailure::Refused(error.reported_detail()),
        })
}

/// A failure's process, without the output it printed, which the review
/// never reads and which would only weigh down the answer.
fn quiet(mut failure: ProcessFailure) -> ProcessFailure {
    failure.stdout.clear();
    failure
}

impl From<GitHubError> for ReviewFailure {
    fn from(error: GitHubError) -> Self {
        if let Some(limit) = error.rate_limit() {
            return Self::RateLimited(limit);
        }
        match error {
            GitHubError::Validation(error) => refused(error),
            GitHubError::Process(failure) => Self::Process(quiet(failure)),
            error => Self::Failed(error.to_string()),
        }
    }
}

impl From<RepositoryError> for ReviewFailure {
    fn from(error: RepositoryError) -> Self {
        match error {
            RepositoryError::Validation(error) => refused(error),
            RepositoryError::Process(failure) => Self::Process(quiet(failure)),
            RepositoryError::PullRequestHeadMoved { expected, actual } => {
                Self::HeadMoved { expected, actual }
            }
            error => Self::Failed(error.to_string()),
        }
    }
}

/// A failure in the form a process that never ran takes, so the review
/// reports it as having changed nothing, in its own words.
fn not_run(program: &str, message: &str) -> ProcessFailure {
    crate::process::process_failure(
        &CommandSpec::new(program),
        ProcessFailureKind::Refused,
        message,
        false,
    )
}

impl ReviewFailure {
    /// As the GitHub service would have failed.
    pub fn into_github(self) -> GitHubError {
        match self {
            Self::Refused(message) => GitHubError::Process(not_run("gh", &message)),
            Self::RateLimited(limit) => GitHubError::RateLimited { limit },
            Self::Process(failure) => GitHubError::Process(failure),
            Self::HeadMoved { expected, actual } => GitHubError::Inspection(
                RepositoryError::PullRequestHeadMoved { expected, actual }.to_string(),
            ),
            Self::Failed(message) => GitHubError::Inspection(message),
        }
    }

    /// As the repository service would have failed.
    pub fn into_repository(self) -> RepositoryError {
        match self {
            Self::Refused(message) => RepositoryError::Process(not_run("git", &message)),
            Self::Process(failure) => RepositoryError::Process(failure),
            Self::HeadMoved { expected, actual } => {
                RepositoryError::PullRequestHeadMoved { expected, actual }
            }
            Self::RateLimited(limit) => RepositoryError::Device(limit.to_string()),
            Self::Failed(message) => RepositoryError::Device(message),
        }
    }
}

#[cfg(test)]
mod tests;
