//! A device window's pull request review: each of its reads and changes
//! asked of the device as a [`ReviewOperation`], which the device's daemon
//! answers with its own gh and Git in the checkout.

use super::{ask_device, predates_request};
use cagents::chat_pictures::{CommittedPicture, Unread};
use cagents::github::{
    AddReviewThreadRequest, FailedStep, GitHubError, GitHubReviewApi, GitHubService, IssueDetail,
    IssuePage, ListPullRequestsRequest, PendingReview, PullRequest, PullRequestActivity,
    PullRequestComment, PullRequestConversation, PullRequestFilePage, PullRequestFiles,
    PullRequestPage, PullRequestReviewThread, ReplyToThreadRequest, ReviewContext,
    ReviewMutationOutcome, ReviewRefresh, SubmitReviewRequest, SubmittedReview,
    polling::{self, RateLimit},
    review_requests,
};
use cagents::github_identity::{GitHubRepoKey, PullRequestKey};
use cagents::repository::{
    CancellationToken, DiffContent, DiffEntry, DiffRequest, Oid, PullRequestFetch, PullRequestGit,
    PullRequestRange, RemoteRecord, RepositoryError, RepositoryReply, RepositoryRequest,
    RepositoryService, ReviewAnswer, ReviewFailure, ReviewOperation,
};
use std::path::{Path, PathBuf};
use std::sync::Arc;

macro_rules! answer {
    ($variant:ident) => {
        |answer| match answer {
            ReviewAnswer::$variant(value) => Some(value),
            _ => None,
        }
    };
}

/// How a window reaches its device. Only a read can give up its connection.
pub type Transport = Arc<
    dyn Fn(RepositoryRequest, Option<&CancellationToken>) -> Result<RepositoryReply, String>
        + Send
        + Sync,
>;

/// What a window says when its device's daemon predates reviewing pull
/// requests, for a device named `device`.
pub fn review_outdated(device: Option<&str>) -> String {
    outdated(device, "review pull requests")
}

/// What a window says when its device's daemon is too old to `act`.
fn outdated(device: Option<&str>, act: &str) -> String {
    match device {
        Some(device) => {
            format!("{device} has an older cagents. Update {device} to {act} here.")
        }
        None => format!("This device has an older cagents. Update it to {act} here."),
    }
}

/// The forge and Git a window reviews the pull requests of `worktree` with:
/// this computer's gh and Git, or in a device window, the device's.
pub fn window_review(worktree: &Path) -> (Arc<dyn GitHubReviewApi>, Arc<dyn PullRequestGit>) {
    if cagents::device::is_remote() {
        let review = Arc::new(DeviceReview::new(worktree.to_path_buf()));
        (review.clone(), review)
    } else {
        (
            Arc::new(GitHubService::system("gh")),
            Arc::new(RepositoryService::system("git")),
        )
    }
}

/// The file of a picture a pull request's text shows, from the repository
/// `worktree` is in: this computer's, at most `limit` bytes of it, or in a
/// device window, the device's, which sends no more than one answer holds.
pub fn window_picture(
    worktree: &Path,
    picture: &CommittedPicture,
    limit: usize,
) -> Result<Vec<u8>, Unread> {
    if cagents::device::is_remote() {
        DeviceReview::new(worktree.to_path_buf()).picture(picture)
    } else {
        picture.read(worktree, limit)
    }
}

/// A review's [`GitHubReviewApi`] and [`PullRequestGit`] on a device, for
/// one checkout there. Cancelling a read lets the window stop waiting
/// even if the device continues working. Changes keep their connection.
#[derive(Clone)]
pub struct DeviceReview {
    worktree: PathBuf,
    device: Option<String>,
    /// The device's GitHub budget in this window: a rate limit its gh meets
    /// pauses only its reviews, never this computer's or another device's.
    scope: String,
    transport: Transport,
}

/// The polling budget scope for a remote device's GitHub calls, shared by
/// its sidebar reads and its pull-request review panes so a rate limit or
/// outage met by either pauses only that device.
pub fn device_polling_scope(device: Option<&str>) -> String {
    format!("device:{}", device.unwrap_or_default())
}

impl DeviceReview {
    /// For the checkout at `worktree` on the window's device.
    pub fn new(worktree: PathBuf) -> Self {
        Self::with_transport(
            worktree,
            cagents::device::selected().map(|device| device.name.clone()),
            Arc::new(|request, cancel| {
                ask_device(request, |operation| match cancel {
                    Some(cancel) => {
                        cagents::device_service::request_for_reader_unless(operation, cancel)
                    }
                    None => cagents::device_service::request_for_reader(operation),
                })
            }),
        )
    }

    /// For `worktree` on `device`, reached through `transport`.
    pub fn with_transport(worktree: PathBuf, device: Option<String>, transport: Transport) -> Self {
        Self {
            scope: device_polling_scope(device.as_deref()),
            worktree,
            device,
            transport,
        }
    }

    /// `read` against the device's GitHub budget.
    fn paced<T>(&self, read: impl FnOnce() -> T) -> T {
        polling::with_scope(&self.scope, read)
    }

    fn ask(
        &self,
        worktree: &Path,
        operation: ReviewOperation,
        cancellation: &CancellationToken,
    ) -> Result<ReviewAnswer, ReviewFailure> {
        if cancellation.is_cancelled() {
            return Err(ReviewFailure::Process(cagents::process::process_failure(
                &cagents::process::CommandSpec::new("gh"),
                cagents::process::ProcessFailureKind::Cancelled,
                "operation was cancelled before launch",
                false,
            )));
        }
        let budget = match &operation {
            ReviewOperation::MatchRemote(_) => None,
            ReviewOperation::MergeBase { key, .. }
            | ReviewOperation::AddSingleThread { key, .. } => {
                Some((key.repository.authority(), "core"))
            }
            ReviewOperation::FailedLog { repository, .. }
            | ReviewOperation::RerunFailedJobs { repository, .. } => {
                Some((repository.authority(), "core"))
            }
            operation => operation
                .repository()
                .map(|repository| (repository.authority(), "graphql")),
        };
        if let Some((host, resource)) = &budget
            && let Some(limit) = self.paced(|| polling::rate_limit_for(host, resource))
        {
            return Err(ReviewFailure::RateLimited(limit));
        }
        // A speculative fetch fills private refs. Its answer, like the
        // header's, can be abandoned if GitHub refuses the review. A
        // submitted change must still learn whether it went through.
        let cancel = matches!(
            operation,
            ReviewOperation::Remotes
                | ReviewOperation::MatchRemote(_)
                | ReviewOperation::FetchRange(_)
                | ReviewOperation::RangeEntries { .. }
                | ReviewOperation::Context(_)
                | ReviewOperation::Refresh(_)
                | ReviewOperation::MergeBase { .. }
                | ReviewOperation::FilePage { .. }
                | ReviewOperation::Files(_)
                | ReviewOperation::Conversation(_)
                | ReviewOperation::PullRequest(_)
                | ReviewOperation::ListPullRequests(_)
                | ReviewOperation::SearchPullRequests { .. }
                | ReviewOperation::PullRequestPage { .. }
                | ReviewOperation::ReviewRequestPage { .. }
                | ReviewOperation::ReviewRequestHistoryPage { .. }
                | ReviewOperation::Picture(_)
                | ReviewOperation::IssuePage { .. }
                | ReviewOperation::Issue(_)
                | ReviewOperation::Activity(..)
                | ReviewOperation::FailedLog { .. }
        )
        .then_some(cancellation);
        let act = match &operation {
            ReviewOperation::IssuePage { .. }
            | ReviewOperation::Issue(_)
            | ReviewOperation::SetIssueState { .. } => "work on issues",
            ReviewOperation::Activity(..) => "show checks and the conversation",
            ReviewOperation::FailedLog { .. } => "show why a check failed",
            ReviewOperation::RerunFailedJobs { .. } => "run failed jobs again",
            _ => "review pull requests",
        };
        let request = RepositoryRequest::Review {
            worktree: worktree.to_path_buf(),
            operation,
        };
        let answer = self.answer(request, cancel, act);
        if let Some((host, resource)) = &budget {
            if let Some(limit) = rate_limit(&answer) {
                self.paced(|| polling::pause(host, limit.with_resource(resource)));
            } else if is_transient_failure(&answer) {
                self.paced(|| polling::failed_scoped(host));
            } else if answer.is_ok() {
                self.paced(|| polling::succeeded(host));
            }
        }
        answer
    }

    fn answer(
        &self,
        request: RepositoryRequest,
        cancel: Option<&CancellationToken>,
        act: &str,
    ) -> Result<ReviewAnswer, ReviewFailure> {
        match (self.transport)(request, cancel).and_then(RepositoryReply::into_review) {
            Ok(answer) => answer,
            // Hanging up is neither a device outage nor a reason to delay
            // the next read. Keep any actual answer, including a rate limit.
            Err(_) if cancel.is_some_and(CancellationToken::is_cancelled) => Err(cancelled_read()),
            // A device that couldn't read the request predates it, so it
            // never ran.
            Err(error) if predates_request(&error) => Err(ReviewFailure::Refused(outdated(
                self.device.as_deref(),
                act,
            ))),
            // Any other unanswered request may have run.
            Err(error) => Err(ReviewFailure::Failed(error)),
        }
    }

    /// The file of `picture`, from the device's repository. A device that
    /// can't be asked, or is too old to answer, has none to show.
    pub fn picture(&self, picture: &CommittedPicture) -> Result<Vec<u8>, Unread> {
        self.git(
            &self.worktree,
            ReviewOperation::Picture(picture.clone()),
            &CancellationToken::new(),
            answer!(Picture),
        )
        .unwrap_or(Err(Unread::Absent))
        .map(|bytes| bytes.0)
    }

    /// GitHub's part of the review.
    fn forge<T>(
        &self,
        operation: ReviewOperation,
        cancellation: &CancellationToken,
        pick: impl FnOnce(ReviewAnswer) -> Option<T>,
    ) -> Result<T, GitHubError> {
        let answer = self
            .ask(&self.worktree, operation, cancellation)
            .map_err(ReviewFailure::into_github)?;
        pick(answer).ok_or_else(|| GitHubError::Inspection(UNEXPECTED.into()))
    }

    /// A change to GitHub. One whose answer was lost may have been made, so
    /// it is reported as unknown rather than as not made, which the pane
    /// would offer to send again. A refusal, from an older device or of a
    /// value, never ran.
    fn change<T>(
        &self,
        operation: ReviewOperation,
        cancellation: &CancellationToken,
        pick: impl FnOnce(ReviewAnswer) -> Option<ReviewMutationOutcome<T>>,
    ) -> Result<ReviewMutationOutcome<T>, GitHubError> {
        let unknown = |message: &str| ReviewMutationOutcome::OutcomeUnknown {
            failure: cagents::process::process_failure(
                // Its answer was lost on the way here, whatever gh did there.
                &cagents::process::CommandSpec::new(self.device.as_deref().unwrap_or("The device")),
                cagents::process::ProcessFailureKind::Io,
                message,
                true,
            ),
        };
        match self.ask(&self.worktree, operation, cancellation) {
            Ok(answer) => Ok(pick(answer).unwrap_or_else(|| unknown(UNEXPECTED))),
            Err(ReviewFailure::Failed(message)) => Ok(unknown(&message)),
            Err(failure) => Err(failure.into_github()),
        }
    }

    /// Git's part of the review, in `worktree`.
    fn git<T>(
        &self,
        worktree: &Path,
        operation: ReviewOperation,
        cancellation: &CancellationToken,
        pick: impl FnOnce(ReviewAnswer) -> Option<T>,
    ) -> Result<T, RepositoryError> {
        let answer = self
            .ask(worktree, operation, cancellation)
            .map_err(ReviewFailure::into_repository)?;
        pick(answer).ok_or_else(|| RepositoryError::Device(UNEXPECTED.into()))
    }
}

fn cancelled_read() -> ReviewFailure {
    ReviewFailure::Process(cagents::process::process_failure(
        &cagents::process::CommandSpec::new("cagents"),
        cagents::process::ProcessFailureKind::Cancelled,
        "device read cancelled",
        true,
    ))
}

const UNEXPECTED: &str = "The device answered the review with something else";

fn failure_is_transient(failure: &ReviewFailure) -> bool {
    match failure {
        ReviewFailure::Failed(_) => true,
        ReviewFailure::Process(failure) => {
            failure.kind != cagents::process::ProcessFailureKind::Cancelled
        }
        _ => false,
    }
}

fn is_transient_failure(answer: &Result<ReviewAnswer, ReviewFailure>) -> bool {
    match answer {
        Err(failure) => failure_is_transient(failure),
        Ok(ReviewAnswer::Viewed(changes)) => changes
            .iter()
            .any(|(_, outcome)| matches!(outcome, Err(failure) if failure_is_transient(failure))),
        _ => false,
    }
}

fn rate_limit(answer: &Result<ReviewAnswer, ReviewFailure>) -> Option<RateLimit> {
    match answer {
        Err(ReviewFailure::RateLimited(limit)) => Some(limit.clone()),
        Ok(ReviewAnswer::Viewed(changes)) => changes.iter().find_map(|(_, outcome)| {
            if let Err(ReviewFailure::RateLimited(limit)) = outcome {
                Some(limit.clone())
            } else {
                None
            }
        }),
        _ => None,
    }
}

impl GitHubReviewApi for DeviceReview {
    fn review_context(
        &self,
        key: &PullRequestKey,
        cancellation: &CancellationToken,
    ) -> Result<ReviewContext, GitHubError> {
        self.forge(
            ReviewOperation::Context(key.clone()),
            cancellation,
            answer!(Context),
        )
    }

    fn review_refresh(
        &self,
        key: &PullRequestKey,
        cancellation: &CancellationToken,
    ) -> Result<ReviewRefresh, GitHubError> {
        self.forge(
            ReviewOperation::Refresh(key.clone()),
            cancellation,
            answer!(Refresh),
        )
        .map(|refresh| *refresh)
    }

    fn review_merge_base(
        &self,
        key: &PullRequestKey,
        base: &str,
        head: &str,
        cancellation: &CancellationToken,
    ) -> Result<String, GitHubError> {
        self.forge(
            ReviewOperation::MergeBase {
                key: key.clone(),
                base: base.into(),
                head: head.into(),
            },
            cancellation,
            answer!(MergeBase),
        )
    }

    fn pull_request_file_page(
        &self,
        key: &PullRequestKey,
        cursor: Option<&str>,
        cancellation: &CancellationToken,
    ) -> Result<PullRequestFilePage, GitHubError> {
        self.forge(
            ReviewOperation::FilePage {
                key: key.clone(),
                cursor: cursor.map(str::to_owned),
            },
            cancellation,
            answer!(FilePage),
        )
    }

    fn pull_request_files(
        &self,
        key: &PullRequestKey,
        cancellation: &CancellationToken,
    ) -> Result<PullRequestFiles, GitHubError> {
        self.forge(
            ReviewOperation::Files(key.clone()),
            cancellation,
            answer!(Files),
        )
    }

    fn conversation(
        &self,
        key: &PullRequestKey,
        cancellation: &CancellationToken,
    ) -> Result<PullRequestConversation, GitHubError> {
        self.forge(
            ReviewOperation::Conversation(key.clone()),
            cancellation,
            answer!(Conversation),
        )
    }

    fn activity(
        &self,
        key: &PullRequestKey,
        cancellation: &CancellationToken,
    ) -> Result<PullRequestActivity, GitHubError> {
        self.forge(
            ReviewOperation::Activity(key.clone()),
            cancellation,
            answer!(Activity),
        )
        .map(|activity| *activity)
    }

    fn failed_log(
        &self,
        repository: &GitHubRepoKey,
        job: u64,
        cancellation: &CancellationToken,
    ) -> Result<Vec<FailedStep>, GitHubError> {
        self.forge(
            ReviewOperation::FailedLog {
                repository: repository.clone(),
                job,
            },
            cancellation,
            answer!(FailedLog),
        )
    }

    fn rerun_failed_jobs(
        &self,
        repository: &GitHubRepoKey,
        run: u64,
        cancellation: &CancellationToken,
    ) -> Result<ReviewMutationOutcome<()>, GitHubError> {
        self.change(
            ReviewOperation::RerunFailedJobs {
                repository: repository.clone(),
                run,
            },
            cancellation,
            answer!(Done),
        )
    }

    fn issue_page(
        &self,
        repository: &GitHubRepoKey,
        open: bool,
        search: &str,
        cursor: Option<&str>,
        cancellation: &CancellationToken,
    ) -> Result<IssuePage, GitHubError> {
        self.forge(
            ReviewOperation::IssuePage {
                repository: repository.clone(),
                open,
                search: search.into(),
                cursor: cursor.map(Into::into),
            },
            cancellation,
            answer!(IssuePage),
        )
    }

    fn issue(
        &self,
        repository: &GitHubRepoKey,
        number: u64,
        cancellation: &CancellationToken,
    ) -> Result<Option<IssueDetail>, GitHubError> {
        self.forge(
            ReviewOperation::Issue(PullRequestKey::new(repository.clone(), number)?),
            cancellation,
            answer!(Issue),
        )
        .map(|issue| issue.map(|issue| *issue))
    }

    fn set_issue_state(
        &self,
        repository: &GitHubRepoKey,
        id: &str,
        state: cagents::work::IssueState,
        cancellation: &CancellationToken,
    ) -> Result<ReviewMutationOutcome<()>, GitHubError> {
        self.change(
            ReviewOperation::SetIssueState {
                repository: repository.clone(),
                issue_id: id.into(),
                state,
            },
            cancellation,
            answer!(Done),
        )
    }

    fn start_review(
        &self,
        repository: &GitHubRepoKey,
        pull_request_id: &str,
        commit_oid: &str,
        cancellation: &CancellationToken,
    ) -> Result<ReviewMutationOutcome<PendingReview>, GitHubError> {
        self.change(
            ReviewOperation::StartReview {
                repository: repository.clone(),
                pull_request_id: pull_request_id.into(),
                commit_oid: commit_oid.into(),
            },
            cancellation,
            answer!(Started),
        )
    }

    fn add_review_thread(
        &self,
        repository: &GitHubRepoKey,
        request: &AddReviewThreadRequest,
        cancellation: &CancellationToken,
    ) -> Result<ReviewMutationOutcome<PullRequestReviewThread>, GitHubError> {
        self.change(
            ReviewOperation::AddThread {
                repository: repository.clone(),
                request: request.clone(),
            },
            cancellation,
            answer!(Thread),
        )
    }

    fn add_single_review_thread(
        &self,
        key: &PullRequestKey,
        commit: &str,
        request: &AddReviewThreadRequest,
        cancellation: &CancellationToken,
    ) -> Result<ReviewMutationOutcome<()>, GitHubError> {
        self.change(
            ReviewOperation::AddSingleThread {
                key: key.clone(),
                commit: commit.into(),
                request: request.clone(),
            },
            cancellation,
            answer!(Done),
        )
    }

    fn reply_to_thread(
        &self,
        repository: &GitHubRepoKey,
        request: &ReplyToThreadRequest,
        cancellation: &CancellationToken,
    ) -> Result<ReviewMutationOutcome<PullRequestComment>, GitHubError> {
        self.change(
            ReviewOperation::Reply {
                repository: repository.clone(),
                request: request.clone(),
            },
            cancellation,
            answer!(Comment),
        )
    }

    fn update_comment(
        &self,
        repository: &GitHubRepoKey,
        comment_id: &str,
        body: &str,
        cancellation: &CancellationToken,
    ) -> Result<ReviewMutationOutcome<PullRequestComment>, GitHubError> {
        self.change(
            ReviewOperation::UpdateComment {
                repository: repository.clone(),
                comment_id: comment_id.into(),
                body: body.into(),
            },
            cancellation,
            answer!(Comment),
        )
    }

    fn add_comment(
        &self,
        repository: &GitHubRepoKey,
        pull_request_id: &str,
        body: &str,
        cancellation: &CancellationToken,
    ) -> Result<ReviewMutationOutcome<()>, GitHubError> {
        self.change(
            ReviewOperation::AddComment {
                repository: repository.clone(),
                pull_request_id: pull_request_id.into(),
                body: body.into(),
            },
            cancellation,
            answer!(Done),
        )
    }

    fn delete_comment(
        &self,
        repository: &GitHubRepoKey,
        comment_id: &str,
        cancellation: &CancellationToken,
    ) -> Result<ReviewMutationOutcome<()>, GitHubError> {
        self.change(
            ReviewOperation::DeleteComment {
                repository: repository.clone(),
                comment_id: comment_id.into(),
            },
            cancellation,
            answer!(Done),
        )
    }

    fn submit_review(
        &self,
        repository: &GitHubRepoKey,
        request: &SubmitReviewRequest,
        cancellation: &CancellationToken,
    ) -> Result<ReviewMutationOutcome<SubmittedReview>, GitHubError> {
        self.change(
            ReviewOperation::Submit {
                repository: repository.clone(),
                request: request.clone(),
            },
            cancellation,
            answer!(Submitted),
        )
    }

    fn discard_review(
        &self,
        repository: &GitHubRepoKey,
        review_id: &str,
        cancellation: &CancellationToken,
    ) -> Result<ReviewMutationOutcome<()>, GitHubError> {
        self.change(
            ReviewOperation::Discard {
                repository: repository.clone(),
                review_id: review_id.into(),
            },
            cancellation,
            answer!(Done),
        )
    }

    fn set_thread_resolved(
        &self,
        repository: &GitHubRepoKey,
        thread_id: &str,
        resolved: bool,
        cancellation: &CancellationToken,
    ) -> Result<ReviewMutationOutcome<()>, GitHubError> {
        self.change(
            ReviewOperation::ResolveThread {
                repository: repository.clone(),
                thread_id: thread_id.into(),
                resolved,
            },
            cancellation,
            answer!(Done),
        )
    }

    fn set_file_viewed(
        &self,
        repository: &GitHubRepoKey,
        pull_request_id: &str,
        path: &str,
        viewed: bool,
        cancellation: &CancellationToken,
    ) -> Result<ReviewMutationOutcome<()>, GitHubError> {
        self.forge(
            ReviewOperation::SetFileViewed {
                repository: repository.clone(),
                pull_request_id: pull_request_id.into(),
                path: path.into(),
                viewed,
            },
            cancellation,
            answer!(Done),
        )
    }

    fn set_files_viewed(
        &self,
        repository: &GitHubRepoKey,
        pr: &str,
        paths: &[String],
        viewed: bool,
        cancellation: &CancellationToken,
    ) -> Vec<(String, Result<ReviewMutationOutcome<()>, GitHubError>)> {
        let operation = ReviewOperation::SetFilesViewed {
            repository: repository.clone(),
            pull_request_id: pr.into(),
            paths: paths.to_vec(),
            viewed,
        };
        let failed = |failure: ReviewFailure| {
            paths
                .iter()
                .map(|path| (path.clone(), Err(failure.clone().into_github())))
                .collect()
        };
        match self.ask(&self.worktree, operation, cancellation) {
            Ok(ReviewAnswer::Viewed(outcomes)) => outcomes
                .into_iter()
                .map(|(path, outcome)| (path, outcome.map_err(ReviewFailure::into_github)))
                .collect(),
            Ok(_) => failed(ReviewFailure::Failed(UNEXPECTED.into())),
            Err(failure) => failed(failure),
        }
    }

    fn list_pull_requests(
        &self,
        request: &ListPullRequestsRequest,
        cancellation: &CancellationToken,
    ) -> Result<Vec<PullRequest>, GitHubError> {
        self.forge(
            ReviewOperation::ListPullRequests(request.clone()),
            cancellation,
            answer!(PullRequests),
        )
    }

    fn search_pull_requests(
        &self,
        repository: &GitHubRepoKey,
        query: &str,
        cursor: Option<&str>,
        cancellation: &CancellationToken,
    ) -> Result<PullRequestPage, GitHubError> {
        self.forge(
            ReviewOperation::SearchPullRequests {
                repository: repository.clone(),
                query: query.into(),
                cursor: cursor.map(str::to_owned),
            },
            cancellation,
            answer!(PullRequestPage),
        )
    }

    fn pull_request_page(
        &self,
        repository: &GitHubRepoKey,
        cursor: Option<&str>,
        cancellation: &CancellationToken,
    ) -> Result<PullRequestPage, GitHubError> {
        self.forge(
            ReviewOperation::PullRequestPage {
                repository: repository.clone(),
                cursor: cursor.map(str::to_owned),
            },
            cancellation,
            answer!(PullRequestPage),
        )
    }

    fn pull_request(
        &self,
        key: &PullRequestKey,
        cancellation: &CancellationToken,
    ) -> Result<PullRequest, GitHubError> {
        self.forge(
            ReviewOperation::PullRequest(key.clone()),
            cancellation,
            answer!(PullRequest),
        )
        .map(|pull_request| *pull_request)
    }

    fn review_request_page(
        &self,
        repository: &GitHubRepoKey,
        cursor: Option<&str>,
        cancellation: &CancellationToken,
    ) -> Result<review_requests::Page, GitHubError> {
        self.forge(
            ReviewOperation::ReviewRequestPage {
                repository: repository.clone(),
                cursor: cursor.map(str::to_owned),
            },
            cancellation,
            answer!(ReviewRequestPage),
        )
    }

    fn review_request_history_page(
        &self,
        key: &PullRequestKey,
        before: Option<&str>,
        cancellation: &CancellationToken,
    ) -> Result<review_requests::HistoryPage, GitHubError> {
        self.forge(
            ReviewOperation::ReviewRequestHistoryPage {
                key: key.clone(),
                before: before.map(str::to_owned),
            },
            cancellation,
            answer!(ReviewRequestHistoryPage),
        )
    }

    fn polling_ready(&self, host: &str, manual: bool) -> bool {
        self.paced(|| polling::ready(host, manual))
    }

    fn polling_rate_limit(&self, host: &str) -> Option<RateLimit> {
        self.paced(|| polling::rate_limit(host))
    }

    fn polling_ready_at(&self, host: &str) -> Option<u64> {
        self.paced(|| polling::ready_at(host))
    }

    fn reader(&self) -> Option<u64> {
        // Reads run with the remote device's credentials, not this computer's.
        None
    }
}

impl PullRequestGit for DeviceReview {
    fn remotes(
        &self,
        worktree: &Path,
        cancellation: &CancellationToken,
    ) -> Result<Vec<RemoteRecord>, RepositoryError> {
        self.git(
            worktree,
            ReviewOperation::Remotes,
            cancellation,
            answer!(Remotes),
        )
    }

    fn matching_remote(
        &self,
        worktree: &Path,
        repository: &GitHubRepoKey,
        cancellation: &CancellationToken,
    ) -> Result<Option<String>, RepositoryError> {
        // Exact matches also work with devices that predate alias matching.
        let remotes = self.remotes(worktree, cancellation)?;
        let exact = cagents::github::remote_for_repository(&remotes, repository);
        if exact.is_some() || !cagents::github::has_review_alias_candidate(&remotes, repository) {
            return Ok(exact);
        }
        self.git(
            worktree,
            ReviewOperation::MatchRemote(repository.clone()),
            cancellation,
            answer!(MatchedRemote),
        )
    }

    fn fetch_pull_request_range(
        &self,
        worktree: &Path,
        fetch: &PullRequestFetch,
        cancellation: &CancellationToken,
    ) -> Result<PullRequestRange, RepositoryError> {
        let range: PullRequestRange = self.git(
            worktree,
            ReviewOperation::FetchRange(fetch.clone()),
            cancellation,
            answer!(Range),
        )?;
        // A device that predates `base` ignores it and answers with the
        // branch's tip, which is another comparison once the branch moved on.
        if fetch
            .base
            .as_ref()
            .is_some_and(|base| *base != range.base_tip)
        {
            return Err(RepositoryError::Device(review_outdated(
                self.device.as_deref(),
            )));
        }
        Ok(range)
    }

    fn range_diff_entries(
        &self,
        worktree: &Path,
        old: &Oid,
        new: &Oid,
        cancellation: &CancellationToken,
    ) -> Result<Vec<DiffEntry>, RepositoryError> {
        self.git(
            worktree,
            ReviewOperation::RangeEntries {
                old: old.clone(),
                new: new.clone(),
            },
            cancellation,
            answer!(Entries),
        )
    }

    /// As any device worktree's comparison is read.
    fn diff(
        &self,
        request: &DiffRequest,
        cancellation: &CancellationToken,
    ) -> Result<DiffContent, RepositoryError> {
        (self.transport)(RepositoryRequest::Diff(request.clone()), Some(cancellation))
            .and_then(RepositoryReply::into_diff)
            .map_err(|error| {
                if cancellation.is_cancelled() {
                    cancelled_read().into_repository()
                } else {
                    RepositoryError::Device(error)
                }
            })
    }

    fn prune_pull_request_refs(
        &self,
        worktree: &Path,
        retain: &[u64],
        cancellation: &CancellationToken,
    ) -> Result<Vec<u64>, RepositoryError> {
        self.git(
            worktree,
            ReviewOperation::PruneRefs {
                retain: retain.to_vec(),
            },
            cancellation,
            answer!(Pruned),
        )
    }
}

#[cfg(test)]
mod tests;
