//! Typed GitHub CLI integration.
//!
//! Authentication remains owned by `gh`.  The service neither requests nor
//! persists tokens, and every repository selector and user value is passed as
//! a distinct process argument.

use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    ffi::OsString,
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Mutex, MutexGuard, mpsc},
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use thiserror::Error;
use url::Url;

use crate::{
    github_status::classify_failure,
    process::{
        CancellationToken, CommandSpec, ProcessExecutor, ProcessFailure, ProcessFailureKind,
        ProcessOutput, SystemProcessExecutor,
    },
};
use cagents_os::credentials::without_credentials;

mod activity;
mod authored;
mod base_checks;
mod branch_heads;
mod check_logs;
pub mod checkout;
#[cfg(feature = "host")]
mod command_context;
mod conditional;
mod failing_checks;
pub mod issue_status;
mod issues;
mod lost_creation;
pub mod merging;
mod numbered;
mod objections;
pub mod polling;
mod repo_cache;
pub use crate::github_status as pr_status;
pub mod review_actions;
mod review_batches;
mod review_refresh;
pub mod review_requests;
mod sidebar;
mod work;
pub use activity::{ActivityEntry, Happened, PullRequestActivity, Reviewer, ReviewerAnswer};
pub use authored::AuthoredPullRequests;
pub use base_checks::{BaseChecks, OnBase};
pub use branch_heads::{BRANCH_HEAD_BATCH, BranchHead, BranchPullRequest};
pub use check_logs::{FailedStep, LogPart, names_a_problem};
pub use conditional::{ProbeOutcome, ProbeState, Revalidation, checks_settling, issues_probe_path};
pub use failing_checks::{BROWSING_CHECKS_WAIT, REFRESH_CHECKS_WAIT};
pub use issues::{IssueDetail, IssuePage, ListedIssue};
pub use lost_creation::UnansweredCreation;
pub use numbered::{Issue, Numbered, PULL_REQUEST_CHECKS_BATCH, PULL_REQUEST_NUMBER_BATCH};
pub use objections::{Objection, asked_for_changes};
pub use review_batches::VIEWED_BATCH_SIZE;
pub use review_refresh::ReviewRefresh;
pub use sidebar::{
    RepositoryRead, SIDEBAR_PULL_REQUEST_LIMIT, SidebarListing, SidebarProbe, SidebarValidator,
    append_recent_history,
};
pub use work::Reading;
pub(crate) use work::required_checks_reported;

/// Hosts that are never GitHub, so gh isn't needed to rule them out.
const OTHER_FORGES: [&str; 3] = ["gitlab.com", "bitbucket.org", "codeberg.org"];

const PR_LIST_FIELDS: &str = "id,number,title,state,isDraft,headRefName,headRefOid,headRepository,headRepositoryOwner,baseRefName,baseRefOid,author,updatedAt,mergedAt,closedAt,url,mergeable,mergeStateStatus,reviewDecision,labels,statusCheckRollup";
const PR_VIEW_FIELDS: &str = "id,number,title,body,state,isDraft,headRefName,headRefOid,headRepository,headRepositoryOwner,baseRefName,baseRefOid,author,createdAt,updatedAt,mergedAt,closedAt,url,mergeable,mergeStateStatus,reviewDecision,labels,additions,deletions,changedFiles,statusCheckRollup";
/// The fields every review comment carries, whichever query returns it.
const REVIEW_COMMENT_FIELDS: &str = "id author{login} body createdAt url viewerDidAuthor viewerCanUpdate viewerCanDelete commentState:state";
/// One review thread with its first page of comments.
const REVIEW_THREAD_FIELDS: &str = "id path line originalLine startLine originalStartLine diffSide startDiffSide isOutdated isResolved isCollapsed viewerCanResolve viewerCanUnresolve comments(first:50){nodes{id author{login} body createdAt url viewerDidAuthor viewerCanUpdate viewerCanDelete commentState:state} pageInfo{hasNextPage endCursor}}";
/// How many pages of review threads one read takes before reporting truncation.
/// GitHub doesn't say in which order it lists them, so any of the first ones
/// left out could be the newest.
const REVIEW_THREAD_PAGES: usize = 12;
/// How many pages of changed files one listing reads before reporting truncation.
const FILE_PAGE_LIMIT: usize = 30;

/// How many `gh` processes may be in flight across the whole process.
///
/// Refreshes are issued one per project and run concurrently, so the per-refresh
/// bound alone would still multiply by the project count. This ceiling is above
/// the one-`gh`-per-project the serial code reached, so it bounds the burst
/// without making a many-project refresh slower than it used to be. Every
/// invocation takes a permit: a review pane's file-by-file mutations and the
/// sidebar's refresh share one budget.
const GH_PROCESS_CONCURRENCY: usize = 12;

/// Permits shared by every `gh` invocation; see [`GH_PROCESS_CONCURRENCY`].
static GH_PERMITS: LazyLock<CheckPermits> =
    LazyLock::new(|| CheckPermits::new(GH_PROCESS_CONCURRENCY));

/// A blocking counting semaphore whose waits wake on capacity or cancellation.
/// Both signals share a bounded channel, while availability and waiter order
/// are protected by one mutex. A canceled selected waiter forwards free capacity.
#[doc(hidden)]
pub struct CheckPermits {
    state: Mutex<PermitState>,
}

struct PermitState {
    available: usize,
    waiters: VecDeque<Arc<mpsc::SyncSender<()>>>,
}

impl PermitState {
    fn wake_next(&mut self) {
        if self.available == 0 {
            return;
        }
        while let Some(waiter) = self.waiters.front() {
            match waiter.try_send(()) {
                Ok(()) | Err(mpsc::TrySendError::Full(())) => break,
                Err(mpsc::TrySendError::Disconnected(())) => {
                    self.waiters.pop_front();
                }
            }
        }
    }
}

impl CheckPermits {
    pub fn new(limit: usize) -> Self {
        Self {
            state: Mutex::new(PermitState {
                available: limit,
                waiters: VecDeque::new(),
            }),
        }
    }

    fn lock(&self) -> MutexGuard<'_, PermitState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// A permit if one is free and nobody waits for it.
    pub fn try_acquire(&self) -> Option<CheckPermit<'_>> {
        let mut state = self.lock();
        if state.available == 0 || !state.waiters.is_empty() {
            return None;
        }
        state.available -= 1;
        Some(CheckPermit(self))
    }

    pub fn acquire(&self, cancellation: &CancellationToken) -> Option<CheckPermit<'_>> {
        if cancellation.is_cancelled() {
            return None;
        }
        let (sender, receiver) = mpsc::sync_channel(1);
        let _cancellation_waker = cancellation.register_signal(sender.clone());
        let sender = Arc::new(sender);
        let waiter = {
            let mut state = self.lock();
            if cancellation.is_cancelled() {
                return None;
            }
            if state.available > 0 && state.waiters.is_empty() {
                state.available -= 1;
                return Some(CheckPermit(self));
            }
            state.waiters.push_back(sender.clone());
            state.wake_next();
            PermitWaiter { pool: self, sender }
        };
        loop {
            receiver.recv().ok()?;
            let mut state = self.lock();
            if cancellation.is_cancelled() {
                return None;
            }
            if state.available > 0
                && state
                    .waiters
                    .front()
                    .is_some_and(|first| Arc::ptr_eq(first, &waiter.sender))
            {
                state.available -= 1;
                return Some(CheckPermit(self));
            }
        }
    }
}

/// Removal is also required on cancellation/unwind: a signaled waiter must not
/// leave the next request asleep while capacity is available.
struct PermitWaiter<'pool> {
    pool: &'pool CheckPermits,
    sender: Arc<mpsc::SyncSender<()>>,
}

impl Drop for PermitWaiter<'_> {
    fn drop(&mut self) {
        let mut state = self.pool.lock();
        state
            .waiters
            .retain(|sender| !Arc::ptr_eq(sender, &self.sender));
        state.wake_next();
    }
}

#[doc(hidden)]
pub struct CheckPermit<'pool>(&'pool CheckPermits);

impl Drop for CheckPermit<'_> {
    fn drop(&mut self) {
        let mut state = self.0.lock();
        state.available += 1;
        state.wake_next();
    }
}

pub use crate::github_identity::{GitHubRepoKey, GitHubValidationError, PullRequestKey};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RemoteValue(pub String);

/// A GraphQL variable, typed so `gh` sends the JSON scalar the schema expects.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GraphQlValue {
    String(String),
    Int(i64),
    Bool(bool),
}

impl From<&str> for GraphQlValue {
    fn from(value: &str) -> Self {
        Self::String(value.to_owned())
    }
}

impl From<String> for GraphQlValue {
    fn from(value: String) -> Self {
        Self::String(value)
    }
}

impl From<u64> for GraphQlValue {
    fn from(value: u64) -> Self {
        Self::Int(i64::try_from(value).unwrap_or(i64::MAX))
    }
}

impl From<bool> for GraphQlValue {
    fn from(value: bool) -> Self {
        Self::Bool(value)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitHubActor {
    pub login: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(rename = "is_bot", default)]
    pub is_bot: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitHubHeadRepository {
    pub name: String,
}

/// What a listing reads of the repository a pull request is opened against.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GitHubBaseRepository {
    pub is_fork: bool,
    /// `None` while it has no commits.
    #[serde(default)]
    pub default_branch_ref: Option<GitHubBranchName>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitHubBranchName {
    pub name: String,
}

/// Source identity is never inferred from the PR's base repository or author.
impl PullRequest {
    /// Keeps only the first sentence of its description. A listing is held
    /// in memory, on disk and in caches other processes read, and shows no
    /// more of it than that.
    pub fn summarize(&mut self) {
        if let Some(body) = self.body.take() {
            self.summary = crate::work::first_sentence(&body);
        }
    }

    pub fn head_repository_key(&self) -> Option<GitHubRepoKey> {
        GitHubRepoKey::new(
            self.url.host_str()?,
            self.url.port(),
            &self.head_repository_owner.as_ref()?.login,
            &self.head_repository.as_ref()?.name,
        )
        .ok()
    }

    pub fn belongs_to_head(&self, repository: &GitHubRepoKey) -> bool {
        self.head_repository_key()
            .is_some_and(|head| head.same_repository(repository))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitHubLabel {
    pub name: String,
    #[serde(default)]
    pub color: String,
    #[serde(default)]
    pub description: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PullRequest {
    /// The GraphQL node id, which every review mutation addresses.
    #[serde(default)]
    pub id: Option<String>,
    pub number: u64,
    pub title: String,
    #[serde(default)]
    pub body: Option<String>,
    /// The first sentence of its description, in a listing that kept no more
    /// of it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    pub state: RemoteValue,
    #[serde(default)]
    pub is_draft: bool,
    pub head_ref_name: String,
    #[serde(default)]
    pub head_ref_oid: String,
    #[serde(default)]
    pub head_repository: Option<GitHubHeadRepository>,
    #[serde(default)]
    pub head_repository_owner: Option<GitHubActor>,
    pub base_ref_name: String,
    /// The base branch tip as the forge last computed the pull request against.
    #[serde(default)]
    pub base_ref_oid: Option<String>,
    /// The repository `url` names, where a listing asked about it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_repository: Option<GitHubBaseRepository>,
    #[serde(default)]
    pub author: Option<GitHubActor>,
    #[serde(default)]
    pub created_at: Option<String>,
    pub updated_at: String,
    /// When it merged, where a listing asked; `None` while it is open.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merged_at: Option<String>,
    /// When it merged or closed, where a listing asked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closed_at: Option<String>,
    pub url: Url,
    #[serde(default)]
    pub mergeable: Option<RemoteValue>,
    #[serde(default)]
    pub merge_state_status: Option<RemoteValue>,
    #[serde(default)]
    pub review_decision: Option<RemoteValue>,
    #[serde(default)]
    pub labels: Vec<GitHubLabel>,
    #[serde(default)]
    pub additions: Option<u64>,
    #[serde(default)]
    pub deletions: Option<u64>,
    #[serde(default)]
    pub changed_files: Option<u64>,
    #[serde(default)]
    pub status_check_rollup: Option<Vec<PullRequestCheckRollup>>,
    /// GitHub's verdict over every check, `SUCCESS`, `FAILURE`, `ERROR`,
    /// `PENDING` or `EXPECTED`, where a listing asked for it: the rollup may
    /// list only some of them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_check_state: Option<RemoteValue>,
    /// How many checks there are, listed or not, where a listing asked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_check_count: Option<u64>,
    /// When its checks were read, in Unix milliseconds, where a listing took
    /// them from a read of their own ([`GitHubService::list_failing_checks`]):
    /// that one can be older than the listing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checks_read_at: Option<u64>,
}

impl PullRequest {
    /// `read`, which it came with, as it vouches for these checks: they can
    /// be from an earlier one.
    pub fn read_with_checks(&self, read: crate::work::Read) -> crate::work::Read {
        crate::work::Read {
            checks_at_unix_ms: self
                .checks_read_at
                .map_or(read.checks_at_unix_ms, |at| at.min(read.checks_at_unix_ms)),
            ..read
        }
    }
}

/// An open pull request numbered `number`, for tests here and in the UI crate.
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn fixture_pull_request(number: u64) -> PullRequest {
    serde_json::from_value(serde_json::json!({
        "id": "PR_1",
        "number": number,
        "title": format!("Change {number}"),
        "body": "",
        "state": "OPEN",
        "isDraft": false,
        "headRefName": "feature",
        "headRefOid": "a".repeat(40),
        "baseRefName": "main",
        "updatedAt": "2026-01-01T00:00:00Z",
        "url": format!("https://github.com/o/r/pull/{number}"),
    }))
    .unwrap()
}

/// The two real GraphQL check variants returned in `gh pr list`'s rollup.
/// Keep conclusions distinct from execution status so a completed failure
/// cannot accidentally become a passing check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "__typename")]
pub enum PullRequestCheckRollup {
    #[serde(rename_all = "camelCase")]
    CheckRun {
        name: String,
        status: RemoteValue,
        #[serde(default)]
        conclusion: Option<RemoteValue>,
        #[serde(default)]
        details_url: Option<String>,
        #[serde(default)]
        started_at: Option<String>,
        #[serde(default)]
        completed_at: Option<String>,
        /// The workflow the run belongs to, when Actions ran it.
        #[serde(default)]
        workflow_name: String,
        /// GitHub's number for that workflow, where a listing asked. Two
        /// workflows can share a name.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        workflow_id: Option<u64>,
        /// What started that workflow, where a listing asked.
        #[serde(default)]
        event: String,
    },
    #[serde(rename_all = "camelCase")]
    StatusContext {
        context: String,
        state: RemoteValue,
        #[serde(default)]
        target_url: Option<String>,
        #[serde(default)]
        created_at: Option<String>,
    },
}

impl PullRequestCheckRollup {
    /// Its conclusion once it completed, and what it is doing until then.
    fn state(&self) -> &RemoteValue {
        match self {
            Self::CheckRun {
                status, conclusion, ..
            } => conclusion
                .as_ref()
                .filter(|value| status.0 == "COMPLETED" && !value.0.is_empty())
                .unwrap_or(status),
            Self::StatusContext { state, .. } => state,
        }
    }

    /// It in the shape of `gh pr checks`, linking `otherwise` where GitHub
    /// gave no link of its own.
    fn summary(&self, otherwise: &Url) -> PullRequestCheck {
        let state = self.state();
        let (name, link, started_at, completed_at, workflow, workflow_id, event) = match self {
            PullRequestCheckRollup::CheckRun {
                name,
                details_url,
                started_at,
                completed_at,
                workflow_name,
                workflow_id,
                event,
                ..
            } => (
                name,
                details_url,
                started_at.clone(),
                completed_at.clone(),
                workflow_name.clone(),
                *workflow_id,
                event.clone(),
            ),
            PullRequestCheckRollup::StatusContext {
                context,
                target_url,
                created_at,
                ..
            } => (
                context,
                target_url,
                created_at.clone(),
                None,
                String::new(),
                None,
                String::new(),
            ),
        };
        PullRequestCheck {
            bucket: RemoteValue(bucket_of(&state.0).into()),
            completed_at,
            description: String::new(),
            event,
            link: link
                .as_deref()
                .and_then(|link| Url::parse(link).ok())
                .unwrap_or_else(|| otherwise.clone()),
            name: name.clone(),
            started_at,
            state: state.clone(),
            workflow,
            workflow_id,
        }
    }
}

/// The bucket `gh pr checks` puts a check in `state` in.
fn bucket_of(state: &str) -> &'static str {
    match state {
        "SUCCESS" | "NEUTRAL" | "SKIPPED" => "pass",
        "FAILURE" | "ERROR" | "CANCELLED" | "TIMED_OUT" | "ACTION_REQUIRED" | "STARTUP_FAILURE"
        | "STALE" => "fail",
        "PENDING" | "EXPECTED" | "QUEUED" | "IN_PROGRESS" | "WAITING" | "REQUESTED" => "pending",
        _ => "unknown",
    }
}

/// What a check in `state` and gh's `bucket` counts as. gh's coarse buckets
/// treat cancellation as failure and skips as passes, so those conclusions
/// come first.
fn counted_as(state: &str, bucket: &str) -> Option<crate::work::CheckState> {
    use crate::work::CheckState;
    match (state, bucket) {
        ("CANCELLED", _) => Some(CheckState::Cancelled),
        ("SKIPPED", _) => Some(CheckState::Skipped),
        (_, "pass") => Some(CheckState::Passed),
        (_, "fail") => Some(CheckState::Failed),
        (_, "pending") => Some(CheckState::Pending),
        _ => None,
    }
}

impl PullRequest {
    /// What each of [`Self::check_summaries`] counts as. A board counts the
    /// checks of every pull request on it each time it is read, so they are
    /// only made into summaries where a later run may have replaced one: that
    /// takes a check that was cancelled.
    fn check_states(&self) -> Vec<Option<crate::work::CheckState>> {
        let listed = self.status_check_rollup.as_deref().unwrap_or_default();
        if listed.iter().any(|check| check.state().0 == "CANCELLED") {
            return self
                .check_summaries()
                .iter()
                .map(PullRequestCheck::work_state)
                .collect();
        }
        listed
            .iter()
            .map(|check| {
                let state = check.state().0.as_str();
                counted_as(state, bucket_of(state))
            })
            .collect()
    }

    /// Whether the rollup has checks its listing left out, past the pages
    /// read, so only its own state speaks for them.
    pub fn has_unlisted_checks(&self) -> bool {
        let listed = self.status_check_rollup.as_ref().map_or(0, Vec::len);
        self.status_check_count
            .is_some_and(|count| count > u64::try_from(listed).unwrap_or(u64::MAX))
    }

    /// Local projection only: the list response already contains every check.
    /// Detailed workflow/description data remains an inspector-only request.
    ///
    /// GitHub lists a cancelled run's checks beside those of the run that
    /// replaced it at the same commit. Those say nothing any more, so they are
    /// left out.
    pub fn check_summaries(&self) -> Vec<PullRequestCheck> {
        without_replaced(
            self.status_check_rollup
                .as_deref()
                .unwrap_or_default()
                .iter()
                .map(|check| check.summary(&self.url))
                .collect(),
        )
    }
}

/// These checks of one commit, less each a later run replaced.
fn without_replaced(checks: Vec<PullRequestCheck>) -> Vec<PullRequestCheck> {
    let replaced = replaced(&checks);
    checks
        .into_iter()
        .zip(replaced)
        .filter_map(|(check, replaced)| (!replaced).then_some(check))
        .collect()
}

/// Which of these checks of one commit a later run replaced.
fn replaced(checks: &[PullRequestCheck]) -> Vec<bool> {
    checks
        .iter()
        .map(|check| checks.iter().any(|other| other.replaces(check)))
        .collect()
}

/// As [`replaced`], for contexts as GraphQL gives them. None is, unless all of
/// them can be read.
pub(crate) fn replaced_contexts(contexts: &[serde_json::Value], link: &Url) -> Vec<bool> {
    contexts
        .iter()
        .map(|context| {
            let mut context = context.clone();
            authored::name_workflow(&mut context);
            let check: PullRequestCheckRollup = serde_json::from_value(context).ok()?;
            Some(check.summary(link))
        })
        .collect::<Option<Vec<_>>>()
        .map_or_else(|| vec![false; contexts.len()], |checks| replaced(&checks))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PullRequestCheck {
    pub bucket: RemoteValue,
    #[serde(default)]
    pub completed_at: Option<String>,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub event: String,
    pub link: Url,
    pub name: String,
    #[serde(default)]
    pub started_at: Option<String>,
    pub state: RemoteValue,
    #[serde(default)]
    pub workflow: String,
    /// GitHub's number for the workflow, where it was asked for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow_id: Option<u64>,
}

impl PullRequestCheck {
    /// What this is a run of: the workflow, the check's name and the event. A
    /// run for a push doesn't stand for a pull request's, as each can check
    /// different things. Nor does one workflow's for that of another with the
    /// same name, where their numbers tell them apart.
    fn run_of(&self) -> (&str, &str, &str, Option<u64>) {
        (&self.workflow, &self.name, &self.event, self.workflow_id)
    }

    /// The last by `order` of the runs of each check of one commit for each
    /// event, sorted by workflow, name and event. Of equals, the last listed.
    pub fn newest_runs<O: Ord>(checks: Vec<Self>, order: impl Fn(&Self) -> O) -> Vec<Self> {
        let mut newest = BTreeMap::<_, Self>::new();
        for check in checks {
            let (workflow, name, event, workflow_id) = check.run_of();
            let run_of = (
                workflow.to_owned(),
                name.to_owned(),
                event.to_owned(),
                workflow_id,
            );
            if newest
                .get(&run_of)
                .is_none_or(|known| order(known) <= order(&check))
            {
                newest.insert(run_of, check);
            }
        }
        newest.into_values().collect()
    }

    /// Whether this is a later run of `cancelled`, a check that was. One that
    /// failed counts however often it runs again, and one that was skipped ran
    /// nothing in its place.
    fn replaces(&self, cancelled: &Self) -> bool {
        // Every pair of a commit's checks is asked about, and few of them are
        // of one that was cancelled, so their links are only read last.
        cancelled.state.0 == "CANCELLED"
            && !matches!(self.state.0.as_str(), "CANCELLED" | "SKIPPED")
            && !self.workflow.is_empty()
            && self.run_of() == cancelled.run_of()
            && self.is_later_than(cancelled)
    }

    /// Whether this began after `other`, a run of the same check. When they
    /// finished doesn't order them: an older run can outlast a newer one that
    /// was cancelled.
    fn is_later_than(&self, other: &Self) -> bool {
        match (self.run_and_job(), other.run_and_job()) {
            (Some(run), Some(other)) => run > other,
            // GitHub writes every time in UTC, so their text orders them. One
            // still to finish may have no start yet.
            _ => self.bucket.0 == "pending" || self.started_at > other.started_at,
        }
    }

    /// The Actions run and job its link names. GitHub numbers both as it makes
    /// them, so a later run has the higher pair, as has a job run again.
    pub fn run_and_job(&self) -> Option<(u64, u64)> {
        // After the owner and the repository, which can have any name.
        let path = self.link.path_segments()?.skip(2).collect::<Vec<_>>();
        let ["actions", "runs", run, "job", job] = path[..] else {
            return None;
        };
        Some((run.parse().ok()?, job.parse().ok()?))
    }

    /// The check's actual state, whatever gh's bucket makes of it.
    pub fn work_state(&self) -> Option<crate::work::CheckState> {
        counted_as(&self.state.0, &self.bucket.0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PullRequestComment {
    /// Absent only for payloads that did not ask for it.
    #[serde(default)]
    pub id: Option<String>,
    pub author: Option<GitHubActor>,
    pub body: String,
    pub created_at: String,
    pub url: Url,
    #[serde(default)]
    pub viewer_did_author: bool,
    #[serde(default)]
    pub viewer_can_update: bool,
    #[serde(default)]
    pub viewer_can_delete: bool,
    /// `PENDING` while the comment belongs to an unsubmitted review; only the
    /// viewer's own pending comments are ever returned.
    #[serde(default)]
    pub comment_state: Option<RemoteValue>,
}

impl PullRequestComment {
    pub fn is_pending(&self) -> bool {
        self.comment_state
            .as_ref()
            .is_some_and(|state| state.0 == "PENDING")
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullRequestReview {
    #[serde(flatten)]
    pub comment: PullRequestComment,
    pub state: RemoteValue,
}

/// Which side of a diff a review comment anchors to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ReviewDiffSide {
    Left,
    Right,
}

impl ReviewDiffSide {
    fn as_graphql(self) -> &'static str {
        match self {
            Self::Left => "LEFT",
            Self::Right => "RIGHT",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullRequestReviewThread {
    pub id: String,
    pub path: String,
    /// The last line of the anchored range in the current diff, or the
    /// original line when the thread is outdated.
    pub line: Option<u64>,
    /// The first line of a multi-line range; `None` for a single line.
    pub start_line: Option<u64>,
    pub side: ReviewDiffSide,
    pub start_side: Option<ReviewDiffSide>,
    pub outdated: bool,
    pub resolved: bool,
    pub collapsed: bool,
    pub viewer_can_resolve: bool,
    pub viewer_can_unresolve: bool,
    pub comments: Vec<PullRequestComment>,
    pub truncated: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullRequestConversation {
    pub threads_truncated: bool,
    pub threads: Vec<PullRequestReviewThread>,
    /// Never read, like `reviews`: nothing shows either. Both stay for the
    /// devices this is exchanged with.
    pub comments: Vec<PullRequestComment>,
    pub reviews: Vec<PullRequestReview>,
    pub truncated: bool,
    /// The account it was read as, whose pending comments are in it. A device
    /// with an older version doesn't say.
    #[serde(default)]
    pub viewer: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Connection<T> {
    nodes: Vec<T>,
    page_info: PageInfo,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PageInfo {
    has_next_page: bool,
    end_cursor: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReviewThreadPage {
    id: String,
    path: String,
    line: Option<u64>,
    original_line: Option<u64>,
    #[serde(default)]
    start_line: Option<u64>,
    #[serde(default)]
    original_start_line: Option<u64>,
    #[serde(default = "right_side")]
    diff_side: ReviewDiffSide,
    #[serde(default)]
    start_diff_side: Option<ReviewDiffSide>,
    is_outdated: bool,
    is_resolved: bool,
    #[serde(default)]
    is_collapsed: bool,
    #[serde(default)]
    viewer_can_resolve: bool,
    #[serde(default)]
    viewer_can_unresolve: bool,
    comments: Connection<PullRequestComment>,
}

fn right_side() -> ReviewDiffSide {
    ReviewDiffSide::Right
}

impl ReviewThreadPage {
    fn into_thread(
        self,
        comments: Vec<PullRequestComment>,
        truncated: bool,
    ) -> PullRequestReviewThread {
        PullRequestReviewThread {
            id: self.id,
            path: self.path,
            line: self.line.or(self.original_line),
            start_line: self.start_line.or(self.original_start_line),
            side: self.diff_side,
            start_side: self.start_diff_side,
            outdated: self.is_outdated,
            resolved: self.is_resolved,
            collapsed: self.is_collapsed,
            viewer_can_resolve: self.viewer_can_resolve,
            viewer_can_unresolve: self.viewer_can_unresolve,
            comments,
            truncated,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GhAuthState {
    Authenticated,
    Unauthenticated,
    Invalid,
    /// gh has a token, and why it couldn't learn from GitHub whether it holds.
    Unchecked(String),
    Unknown(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GhAuthStatus {
    pub host: String,
    pub login: Option<String>,
    pub state: GhAuthState,
    pub scopes: Option<String>,
    pub git_protocol: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PullRequestStateFilter {
    Open,
    Closed,
    Merged,
    All,
}

impl PullRequestStateFilter {
    fn as_str(&self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Closed => "closed",
            Self::Merged => "merged",
            Self::All => "all",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListPullRequestsRequest {
    pub repository: GitHubRepoKey,
    pub state: PullRequestStateFilter,
    pub limit: u16,
}

/// A cursor page, so repositories with many open PRs remain fully browsable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullRequestPage {
    pub pull_requests: Vec<PullRequest>,
    pub next_cursor: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreatePullRequestRequest {
    pub repository: GitHubRepoKey,
    pub base: String,
    pub head: String,
    pub title: String,
    pub body: String,
    pub draft: bool,
    pub labels: Vec<String>,
    pub reviewers: Vec<String>,
    /// An earlier sending GitHub's answer to was lost: what that made is
    /// looked for first. An older device doesn't look, and GitHub still
    /// refuses a second open one between the same branches.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unanswered: Option<UnansweredCreation>,
}

impl CreatePullRequestRequest {
    pub fn validate(&self) -> Result<(), GitHubValidationError> {
        self.repository.validate()?;
        for (field, value) in [
            ("base", self.base.as_str()),
            ("head", self.head.as_str()),
            ("title", self.title.as_str()),
        ] {
            if value.is_empty()
                || value
                    .bytes()
                    .any(|byte| byte == 0 || byte.is_ascii_control())
            {
                return Err(GitHubValidationError::InvalidField {
                    field,
                    reason: "must be non-empty and contain no control characters".into(),
                });
            }
        }
        if self.body.as_bytes().contains(&0) {
            return Err(GitHubValidationError::InvalidField {
                field: "body",
                reason: "must not contain NUL".into(),
            });
        }
        for value in self.labels.iter().chain(&self.reviewers) {
            if value.is_empty()
                || value
                    .bytes()
                    .any(|byte| byte == 0 || byte.is_ascii_control())
            {
                return Err(GitHubValidationError::InvalidField {
                    field: "label_or_reviewer",
                    reason: "must be non-empty and contain no control characters".into(),
                });
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum PullRequestCreationOutcome {
    Created {
        key: PullRequestKey,
        url: Url,
        pull_request: Option<Box<PullRequest>>,
        normalization_warning: Option<Box<ProcessFailure>>,
    },
    NotCreated {
        failure: ProcessFailure,
        /// The pull request that was there already, where it could be read:
        /// the open one, or one an earlier sending made, maybe merged or
        /// closed since. An older device never says.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        existing: Option<Box<PullRequest>>,
    },
    OutcomeUnknown {
        failure: ProcessFailure,
    },
}

impl PullRequestCreationOutcome {
    /// The outcome with each [`ProcessFailure::without_credentials`], which
    /// [`CreationRefusal::of`] reads as it does the original.
    pub fn without_credentials(self) -> Self {
        match self {
            Self::Created {
                key,
                url,
                pull_request,
                normalization_warning,
            } => Self::Created {
                key,
                url,
                pull_request,
                normalization_warning: normalization_warning
                    .map(|warning| Box::new(warning.without_credentials())),
            },
            Self::NotCreated { failure, existing } => Self::NotCreated {
                failure: naming_open_pull_request(failure),
                existing,
            },
            Self::OutcomeUnknown { failure } => Self::OutcomeUnknown {
                failure: naming_open_pull_request(failure),
            },
        }
    }
}

/// `failure` without credentials. A window links to the pull request that is
/// already open, and a repository's name can look like a key, so an address
/// that would change for it is given as cagents writes that pull request's.
fn naming_open_pull_request(failure: ProcessFailure) -> ProcessFailure {
    let printed = {
        let said = String::from_utf8_lossy(&failure.stderr);
        open_pull_request(&said).map(|address| said[address].to_owned())
    };
    let mut failure = failure.without_credentials();
    if let Some(printed) = printed {
        let mut said = String::from_utf8_lossy(&failure.stderr).into_owned();
        if let Some(shown) = open_pull_request(&said)
            && said[shown.clone()] != printed
            && let Some(page) = pull_request_page(&printed)
        {
            said.replace_range(shown, &page);
            failure.stderr = said.into_bytes();
        }
    }
    failure
}

/// The page of the pull request `address` names, whatever else is written in
/// it, where the names are ones GitHub gives.
fn pull_request_page(address: &str) -> Option<String> {
    let key = PullRequestKey::from_url(address).ok()?;
    let given = |name: &str| {
        name.bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
    };
    (given(&key.repository.owner) && given(&key.repository.name))
        .then(|| key.repository.pull_request_url(key.number))
}

/// Where gh gives the address of the branch's open pull request, which it
/// found before asking GitHub for another.
fn open_pull_request(said: &str) -> Option<std::ops::Range<usize>> {
    const FOUND: &str = " already exists:";
    if !said.contains("a pull request for branch ") {
        return None;
    }
    let after = said.find(FOUND)? + FOUND.len();
    let rest = &said[after..];
    let start = after + (rest.len() - rest.trim_start().len());
    let address = &said[start..];
    let length = address.find(char::is_whitespace).unwrap_or(address.len());
    Some(start..start + length)
}

/// Why no pull request was created, where what gh said proves it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CreationRefusal {
    AlreadyOpen { url: Option<Url> },
    HeadMissing,
    BaseMissing,
    NothingToMerge,
    NotAllowed,
}

impl CreationRefusal {
    /// `None` leaves the outcome unknown: a failure is taken for a refusal
    /// only in words gh or GitHub uses when it made no pull request.
    pub fn of(failure: &ProcessFailure) -> Option<Self> {
        if failure.kind != ProcessFailureKind::Exit {
            return None;
        }
        let said = String::from_utf8_lossy(&failure.stderr);
        if let Some(address) = open_pull_request(&said) {
            return Some(Self::AlreadyOpen {
                url: Url::parse(&said[address]).ok(),
            });
        }
        // gh says "update failed" once there is a pull request.
        let (_, reason) = said.split_once("pull request create failed:")?;
        // gh names the field each error is about. One beneath the mutation
        // means it ran, and only reading what it made was refused.
        if reason.contains("(createPullRequest.") {
            return None;
        }
        let says = |phrase: &str| reason.contains(phrase);
        // GitHub lists everything a missing branch leads to, "No commits
        // between" included, so the branches come first.
        let base_missing = says("Base ref must be a branch");
        if says("Head ref must be a branch") || (!base_missing && says("Head sha can't be blank")) {
            Some(Self::HeadMissing)
        } else if base_missing {
            Some(Self::BaseMissing)
        } else if says("No commits between") {
            Some(Self::NothingToMerge)
        } else if says("A pull request already exists") {
            Some(Self::AlreadyOpen { url: None })
        } else if says("(createPullRequest)")
            && (says("Resource not accessible")
                || says("must be a collaborator")
                || says("does not have the correct permissions"))
        {
            // Reading anything can be refused in these words, so they count
            // only of the mutation itself.
            Some(Self::NotAllowed)
        } else {
            None
        }
    }
}

/// The forge's per-viewer record of whether a changed file has been looked at.
/// `Dismissed` is GitHub's own state for a file that changed after it was
/// marked viewed; it renders unviewed but is distinct so a client can say why.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum FileViewedState {
    Viewed,
    Unviewed,
    Dismissed,
    #[serde(other)]
    Unknown,
}

impl FileViewedState {
    pub fn is_viewed(self) -> bool {
        matches!(self, Self::Viewed)
    }
}

fn unviewed() -> FileViewedState {
    FileViewedState::Unviewed
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PullRequestFile {
    pub path: String,
    #[serde(default)]
    pub additions: u64,
    #[serde(default)]
    pub deletions: u64,
    #[serde(default)]
    pub change_type: Option<RemoteValue>,
    #[serde(default = "unviewed")]
    pub viewer_viewed_state: FileViewedState,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PullRequestFiles {
    pub files: Vec<PullRequestFile>,
    /// More pages existed than [`FILE_PAGE_LIMIT`] reads.
    pub truncated: bool,
}

/// One independently requested file page, pinned to the viewer and diff revision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullRequestFilePage {
    pub files: Vec<PullRequestFile>,
    pub next_cursor: Option<String>,
    pub pull_request_id: String,
    pub head_oid: String,
    pub base_oid: String,
    pub viewer: String,
}

/// The viewer's unsubmitted review, if one exists. GitHub keeps at most one
/// per viewer per pull request, and only its owner can see it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingReview {
    pub id: String,
    pub comment_count: u64,
    pub commit_oid: Option<String>,
}

/// What a review pane needs before its first mutation: the node id every
/// mutation addresses, the endpoints its diff must match, and whether a
/// pending review already exists to adopt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewContext {
    pub pull_request_id: String,
    pub head_oid: String,
    pub base_oid: String,
    pub viewer: String,
    pub viewer_is_author: bool,
    pub pending: Option<PendingReview>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewEvent {
    Approve,
    Comment,
    RequestChanges,
}

impl ReviewEvent {
    fn as_graphql(self) -> &'static str {
        match self {
            Self::Approve => "APPROVE",
            Self::Comment => "COMMENT",
            Self::RequestChanges => "REQUEST_CHANGES",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Approve => "Approve",
            Self::Comment => "Comment",
            Self::RequestChanges => "Request changes",
        }
    }
}

/// What a new review thread is attached to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReviewThreadSubject {
    /// One line, or an inclusive `start_line..=line` range, of the pull
    /// request's current diff.
    Lines {
        line: u64,
        side: ReviewDiffSide,
        start_line: Option<u64>,
        start_side: Option<ReviewDiffSide>,
    },
    /// The file as a whole rather than any line of it.
    File,
}

/// A new thread on a file of the pull request, attached to a pending review.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AddReviewThreadRequest {
    pub review_id: String,
    pub path: String,
    pub subject: ReviewThreadSubject,
    pub body: String,
}

impl AddReviewThreadRequest {
    pub fn validate(&self) -> Result<(), GitHubValidationError> {
        validate_node_id("review_id", &self.review_id)?;
        validate_review_path(&self.path)?;
        validate_comment_body(&self.body)?;
        let ReviewThreadSubject::Lines {
            line,
            side,
            start_line,
            start_side,
        } = self.subject
        else {
            return Ok(());
        };
        if line == 0 {
            return Err(GitHubValidationError::InvalidField {
                field: "line",
                reason: "must be at least 1".into(),
            });
        }
        // A one-line range (`start_line == line`) is legal; only an inverted
        // same-side range is not. Cross-side ranges compare line numbers from
        // two versions of the file, where `start > line` can be valid.
        if let Some(start) = start_line
            && (start == 0 || (start_side.unwrap_or(side) == side && start > line))
        {
            return Err(GitHubValidationError::InvalidField {
                field: "start_line",
                reason: "must be at least 1 and not after the last line".into(),
            });
        }
        if start_side.is_some() && start_line.is_none() {
            return Err(GitHubValidationError::InvalidField {
                field: "start_side",
                reason: "needs a start line".into(),
            });
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplyToThreadRequest {
    pub thread_id: String,
    /// Attach the reply to a pending review instead of posting it at once.
    pub review_id: Option<String>,
    pub body: String,
}

impl ReplyToThreadRequest {
    pub fn validate(&self) -> Result<(), GitHubValidationError> {
        validate_node_id("thread_id", &self.thread_id)?;
        if let Some(review) = &self.review_id {
            validate_node_id("review_id", review)?;
        }
        validate_comment_body(&self.body)
    }
}

/// Submits the pending review `review_id` with `event`, or, when there is no
/// pending review, creates and submits one in a single mutation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubmitReviewRequest {
    pub pull_request_id: String,
    /// The commit the confirmation surface names: the pending review's own, or
    /// the head a new one is created on.
    pub commit_oid: String,
    pub review_id: Option<String>,
    pub event: ReviewEvent,
    pub body: String,
}

impl SubmitReviewRequest {
    pub fn validate(&self) -> Result<(), GitHubValidationError> {
        validate_node_id("pull_request_id", &self.pull_request_id)?;
        validate_review_oid(&self.commit_oid)?;
        if let Some(review) = &self.review_id {
            validate_node_id("review_id", review)?;
        }
        validate_text("body", &self.body)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubmittedReview {
    pub id: String,
    pub state: RemoteValue,
    pub url: Url,
}

/// The three things a forge mutation can have done, in the same shape as
/// [`PullRequestCreationOutcome`]: a caller may retry `NotApplied` freely but
/// must reconcile `OutcomeUnknown` before retrying, or it risks a duplicate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReviewMutationOutcome<T> {
    Applied(T),
    NotApplied { failure: ProcessFailure },
    OutcomeUnknown { failure: ProcessFailure },
}

impl<T> ReviewMutationOutcome<T> {
    /// The outcome with its [`ProcessFailure::without_credentials`].
    pub fn without_credentials(self) -> Self {
        match self {
            Self::Applied(value) => Self::Applied(value),
            Self::NotApplied { failure } => Self::NotApplied {
                failure: failure.without_credentials(),
            },
            Self::OutcomeUnknown { failure } => Self::OutcomeUnknown {
                failure: failure.without_credentials(),
            },
        }
    }

    pub fn map<U>(self, map: impl FnOnce(T) -> U) -> ReviewMutationOutcome<U> {
        match self {
            Self::Applied(value) => ReviewMutationOutcome::Applied(map(value)),
            Self::NotApplied { failure } => ReviewMutationOutcome::NotApplied { failure },
            Self::OutcomeUnknown { failure } => ReviewMutationOutcome::OutcomeUnknown { failure },
        }
    }
}

#[doc(hidden)]
pub fn validate_node_id(field: &'static str, value: &str) -> Result<(), GitHubValidationError> {
    let valid = !value.is_empty()
        && value.len() <= 256
        && value.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'=' | b'+' | b'/' | b':')
        });
    if valid {
        Ok(())
    } else {
        Err(GitHubValidationError::InvalidField {
            field,
            reason: "must be a GraphQL node id".into(),
        })
    }
}

#[doc(hidden)]
pub fn validate_review_oid(value: &str) -> Result<(), GitHubValidationError> {
    if matches!(value.len(), 40 | 64) && value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        Ok(())
    } else {
        Err(GitHubValidationError::InvalidField {
            field: "commit_oid",
            reason: "must be a full Git object ID".into(),
        })
    }
}

pub(crate) fn validate_text(field: &'static str, value: &str) -> Result<(), GitHubValidationError> {
    if value.as_bytes().contains(&0) {
        Err(GitHubValidationError::InvalidField {
            field,
            reason: "must not contain NUL".into(),
        })
    } else {
        Ok(())
    }
}

/// GitHub's ceiling for a comment body, in bytes.
const MAX_COMMENT_BODY_BYTES: usize = 65_536;

#[doc(hidden)]
pub fn validate_comment_body(body: &str) -> Result<(), GitHubValidationError> {
    validate_text("body", body)?;
    if body.trim().is_empty() {
        Err(GitHubValidationError::InvalidField {
            field: "body",
            reason: "must not be empty".into(),
        })
    } else if body.len() > MAX_COMMENT_BODY_BYTES {
        Err(GitHubValidationError::InvalidField {
            field: "body",
            reason: format!("must be at most {MAX_COMMENT_BODY_BYTES} bytes"),
        })
    } else {
        Ok(())
    }
}

/// A path as the forge reports it: repository-relative, slash-separated, and
/// never one Git would refuse to name.
#[doc(hidden)]
pub fn validate_review_path(path: &str) -> Result<(), GitHubValidationError> {
    let invalid = path.is_empty()
        || path.starts_with('/')
        || path.ends_with('/')
        || path
            .bytes()
            .any(|byte| byte == 0 || byte.is_ascii_control())
        || path
            .split('/')
            .any(|segment| segment.is_empty() || segment == "." || segment == "..");
    if invalid {
        Err(GitHubValidationError::InvalidField {
            field: "path",
            reason: "must be a repository-relative file path".into(),
        })
    } else {
        Ok(())
    }
}

/// Everything a review surface asks the forge, behind one object so a shell
/// can hand its state machine a fake and so a later HTTP transport is a
/// drop-in. Reads return the forge's answer or a typed error; mutations
/// return a [`ReviewMutationOutcome`] once their inputs validate.
pub trait GitHubReviewApi: Send + Sync {
    fn review_context(
        &self,
        key: &PullRequestKey,
        cancellation: &CancellationToken,
    ) -> Result<ReviewContext, GitHubError>;

    /// A transport may fuse these reads into one inexpensive refresh query.
    fn review_refresh(
        &self,
        key: &PullRequestKey,
        cancellation: &CancellationToken,
    ) -> Result<ReviewRefresh, GitHubError> {
        Ok(ReviewRefresh {
            context: self.review_context(key, cancellation)?,
            files: self.pull_request_file_page(key, None, cancellation)?,
            metadata: None,
            objections: None,
            merging: None,
        })
    }

    /// Left-side anchors use the merge base, not the moving base branch tip.
    fn review_merge_base(
        &self,
        _key: &PullRequestKey,
        _base: &str,
        _head: &str,
        _cancellation: &CancellationToken,
    ) -> Result<String, GitHubError> {
        Err(GitHubError::Inspection(
            "Refresh this diff to verify its left-side anchor".into(),
        ))
    }

    fn pull_request_file_page(
        &self,
        key: &PullRequestKey,
        cursor: Option<&str>,
        cancellation: &CancellationToken,
    ) -> Result<PullRequestFilePage, GitHubError>;

    fn pull_request_files(
        &self,
        key: &PullRequestKey,
        cancellation: &CancellationToken,
    ) -> Result<PullRequestFiles, GitHubError>;

    fn conversation(
        &self,
        key: &PullRequestKey,
        cancellation: &CancellationToken,
    ) -> Result<PullRequestConversation, GitHubError>;

    /// Its conversation, checks and links, which nothing else waits for.
    fn activity(
        &self,
        _key: &PullRequestKey,
        _cancellation: &CancellationToken,
    ) -> Result<PullRequestActivity, GitHubError> {
        Err(GitHubError::Inspection(
            "The conversation is unavailable with this review service".into(),
        ))
    }

    /// What the steps of the Actions job `job` that failed said, shortened.
    fn failed_log(
        &self,
        _repository: &GitHubRepoKey,
        _job: u64,
        _cancellation: &CancellationToken,
    ) -> Result<Vec<FailedStep>, GitHubError> {
        Err(GitHubError::Inspection(
            "Logs are unavailable with this review service".into(),
        ))
    }

    /// Has the failed jobs of the Actions run `run` run again.
    fn rerun_failed_jobs(
        &self,
        _repository: &GitHubRepoKey,
        _run: u64,
        _cancellation: &CancellationToken,
    ) -> Result<ReviewMutationOutcome<()>, GitHubError> {
        Err(GitHubError::Inspection(
            "Running checks again is unavailable with this review service".into(),
        ))
    }

    /// The open issues of `repository`, or the closed ones, that match `search`
    /// where it says anything.
    fn issue_page(
        &self,
        _repository: &GitHubRepoKey,
        _open: bool,
        _search: &str,
        _cursor: Option<&str>,
        _cancellation: &CancellationToken,
    ) -> Result<IssuePage, GitHubError> {
        Err(GitHubError::Inspection(
            "Issues are unavailable with this review service".into(),
        ))
    }

    /// An issue with its conversation, or `None` where `number` is a pull
    /// request's.
    fn issue(
        &self,
        _repository: &GitHubRepoKey,
        _number: u64,
        _cancellation: &CancellationToken,
    ) -> Result<Option<IssueDetail>, GitHubError> {
        Err(GitHubError::Inspection(
            "Issues are unavailable with this review service".into(),
        ))
    }

    /// Closes the issue with the ID `id` as `state` says, or reopens it.
    fn set_issue_state(
        &self,
        _repository: &GitHubRepoKey,
        _id: &str,
        _state: crate::work::IssueState,
        _cancellation: &CancellationToken,
    ) -> Result<ReviewMutationOutcome<()>, GitHubError> {
        Err(GitHubError::Inspection(
            "Issues are unavailable with this review service".into(),
        ))
    }

    /// Creates the viewer's pending review; fails at the forge if one exists.
    fn start_review(
        &self,
        repository: &GitHubRepoKey,
        pull_request_id: &str,
        commit_oid: &str,
        cancellation: &CancellationToken,
    ) -> Result<ReviewMutationOutcome<PendingReview>, GitHubError>;

    fn add_review_thread(
        &self,
        repository: &GitHubRepoKey,
        request: &AddReviewThreadRequest,
        cancellation: &CancellationToken,
    ) -> Result<ReviewMutationOutcome<PullRequestReviewThread>, GitHubError>;

    fn add_single_review_thread(
        &self,
        _key: &PullRequestKey,
        _commit: &str,
        _request: &AddReviewThreadRequest,
        _cancellation: &CancellationToken,
    ) -> Result<ReviewMutationOutcome<()>, GitHubError> {
        Err(GitHubError::Inspection(
            "Single comments are unavailable with this review service".into(),
        ))
    }

    /// Comments on the pull request itself, outside any review.
    fn add_comment(
        &self,
        _repository: &GitHubRepoKey,
        _pull_request_id: &str,
        _body: &str,
        _cancellation: &CancellationToken,
    ) -> Result<ReviewMutationOutcome<()>, GitHubError> {
        Err(GitHubError::Inspection(
            "Comments are unavailable with this review service".into(),
        ))
    }

    fn reply_to_thread(
        &self,
        repository: &GitHubRepoKey,
        request: &ReplyToThreadRequest,
        cancellation: &CancellationToken,
    ) -> Result<ReviewMutationOutcome<PullRequestComment>, GitHubError>;

    fn update_comment(
        &self,
        repository: &GitHubRepoKey,
        comment_id: &str,
        body: &str,
        cancellation: &CancellationToken,
    ) -> Result<ReviewMutationOutcome<PullRequestComment>, GitHubError>;

    fn delete_comment(
        &self,
        repository: &GitHubRepoKey,
        comment_id: &str,
        cancellation: &CancellationToken,
    ) -> Result<ReviewMutationOutcome<()>, GitHubError>;

    fn submit_review(
        &self,
        repository: &GitHubRepoKey,
        request: &SubmitReviewRequest,
        cancellation: &CancellationToken,
    ) -> Result<ReviewMutationOutcome<SubmittedReview>, GitHubError>;

    /// Deletes a pending review and every comment in it.
    fn discard_review(
        &self,
        repository: &GitHubRepoKey,
        review_id: &str,
        cancellation: &CancellationToken,
    ) -> Result<ReviewMutationOutcome<()>, GitHubError>;

    fn set_thread_resolved(
        &self,
        repository: &GitHubRepoKey,
        thread_id: &str,
        resolved: bool,
        cancellation: &CancellationToken,
    ) -> Result<ReviewMutationOutcome<()>, GitHubError>;

    fn set_file_viewed(
        &self,
        repository: &GitHubRepoKey,
        pull_request_id: &str,
        path: &str,
        viewed: bool,
        cancellation: &CancellationToken,
    ) -> Result<ReviewMutationOutcome<()>, GitHubError>;

    fn set_files_viewed(
        &self,
        repository: &GitHubRepoKey,
        pr: &str,
        paths: &[String],
        viewed: bool,
        cancellation: &CancellationToken,
    ) -> Vec<(String, Result<ReviewMutationOutcome<()>, GitHubError>)> {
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

    /// The pull requests a review surface offers to open.
    fn list_pull_requests(
        &self,
        request: &ListPullRequestsRequest,
        cancellation: &CancellationToken,
    ) -> Result<Vec<PullRequest>, GitHubError>;

    fn search_pull_requests(
        &self,
        _repository: &GitHubRepoKey,
        _query: &str,
        _cursor: Option<&str>,
        _cancellation: &CancellationToken,
    ) -> Result<PullRequestPage, GitHubError> {
        Err(GitHubError::Inspection(
            "Repository search is unavailable".into(),
        ))
    }

    fn pull_request_page(
        &self,
        repository: &GitHubRepoKey,
        cursor: Option<&str>,
        cancellation: &CancellationToken,
    ) -> Result<PullRequestPage, GitHubError>;

    fn pull_request(
        &self,
        key: &PullRequestKey,
        cancellation: &CancellationToken,
    ) -> Result<PullRequest, GitHubError>;

    fn review_request_page(
        &self,
        _repository: &GitHubRepoKey,
        _cursor: Option<&str>,
        _cancellation: &CancellationToken,
    ) -> Result<review_requests::Page, GitHubError> {
        Err(GitHubError::Inspection(
            "Review request discovery is unavailable".into(),
        ))
    }

    fn review_request_history_page(
        &self,
        _key: &PullRequestKey,
        _before: Option<&str>,
        _cancellation: &CancellationToken,
    ) -> Result<review_requests::HistoryPage, GitHubError> {
        Err(GitHubError::Inspection(
            "Review request history is unavailable".into(),
        ))
    }

    /// Whether the budget of the gh this asks admits a read of `host` now,
    /// as [`polling::ready`] answers for this computer's.
    fn polling_ready(&self, host: &str, manual: bool) -> bool {
        polling::ready(host, manual)
    }

    /// The rate limit pausing this gh's reads of `host`, if one is.
    fn polling_rate_limit(&self, host: &str) -> Option<polling::RateLimit> {
        polling::rate_limit(host)
    }

    /// The next wall-clock instant (epoch seconds) when an automatic read of
    /// `host` may run, including transient-failure backoff and rate-limit
    /// pauses, as [`polling::ready_at`] answers for this computer's gh.
    fn polling_ready_at(&self, host: &str) -> Option<u64> {
        polling::ready_at(host)
    }

    /// The credential digest under which this API reads GitHub, when known, so
    /// cross-surface pull request observations only stand in for reads made
    /// with the same credentials.
    fn reader(&self) -> Option<u64> {
        crate::github_status::credential_fingerprint()
            .ok()
            .map(|credential| crate::work::Read::new(&credential, 0).reader)
    }
}

#[derive(Debug, Clone, Error)]
pub enum GitHubError {
    #[error("{limit}")]
    RateLimited { limit: polling::RateLimit },
    #[error(transparent)]
    Validation(#[from] GitHubValidationError),
    #[error(transparent)]
    Process(#[from] ProcessFailure),
    #[error("Your GitHub CLI is too old for cagents. Update it from https://cli.github.com.")]
    UnsupportedAuthStatus { failure: Box<ProcessFailure> },
    #[error("GitHub authentication is required for {host}")]
    AuthenticationRequired {
        host: String,
        failure: Box<ProcessFailure>,
    },
    #[error("invalid gh JSON: {message}")]
    InvalidJson { message: String, excerpt: Vec<u8> },
    #[error("invalid gh response: {source}")]
    InvalidResponse {
        #[source]
        source: Box<GitHubError>,
        process: ProcessOutput,
    },
    #[error("gh returned no active account for {0}")]
    NoActiveAccount(String),
    /// Renamed or moved since its name was resolved, to this one.
    #[error("GitHub now calls this repository {0}")]
    Renamed(String),
    #[error("{0}")]
    Inspection(String),
}

const DEVICE_TRANSPORT_UNAVAILABLE: &str =
    "Lost the connection while reading GitHub. Check your connection and try again.";

/// Whether what `gh` or `git` said about a read of GitHub, as
/// [`GitHubError::reported_detail`] gives it, is that this computer couldn't
/// connect, rather than what GitHub answered.
pub fn is_connection_failure(reason: &str) -> bool {
    const SAID: &[&str] = &[
        // gh, of a name it couldn't look up.
        "error connecting to ",
        // Its Go client, of any other failure to connect.
        "dial tcp",
        "tls handshake timeout",
        // git's curl.
        "could not resolve host",
        "couldn't connect to server",
        "could not connect to server",
        "failed to connect to ",
    ];
    let reason = reason.to_ascii_lowercase();
    SAID.iter().any(|said| reason.contains(said))
}

/// Whether `reason` is that GitHub doesn't accept the token it was sent.
fn is_token_rejection(reason: &str) -> bool {
    let reason = reason.to_ascii_lowercase();
    ["http 401", "error: 401", "bad credentials"]
        .iter()
        .any(|said| reason.contains(said))
}

/// Whether `reason` is that this account can't see or use the repository.
fn is_access_refusal(reason: &str) -> bool {
    let lower = reason.to_ascii_lowercase();
    is_token_rejection(reason)
        || [
            "could not resolve to a repository",
            "http 403",
            "error: 403",
            // GitHub's REST answer for a repository this account can't see.
            // Only reads of a whole repository are asked about here.
            "http 404",
            "saml enforcement",
            "required scopes",
        ]
        .iter()
        .any(|said| lower.contains(said))
}

impl GitHubError {
    /// What a surface reports about this failure: for a `gh` that exited
    /// non-zero, the line it wrote about why, rather than its exit status.
    ///
    /// One bounded line, without any credential `gh` may have quoted, since
    /// it is shown, and kept in what the daemon sends its windows.
    pub fn reported_detail(&self) -> String {
        match self {
            Self::Process(failure) => failure.reported_detail(),
            other => other.to_string(),
        }
    }

    /// Whether GitHub answered of another repository than the one asked about,
    /// as it does once that has been renamed or moved.
    pub fn answers_another_repository(&self) -> bool {
        match self {
            Self::Renamed(_)
            | Self::Validation(GitHubValidationError::InvalidPullRequestUrl(_)) => true,
            Self::InvalidResponse { source, .. } => source.answers_another_repository(),
            _ => false,
        }
    }

    /// Whether GitHub failed, or took too long, to answer, as it does when a
    /// query asks too much of it. A failure to connect, a refusal and a rate
    /// limit say nothing of the query.
    ///
    /// Our own time limit on `gh` counts too, though nothing then tells a slow
    /// answer from a network that hangs. A caller that asks for less at once
    /// waits that limit out twice on such a network, and goes on asking for
    /// less once it is back.
    pub fn is_unanswered(&self) -> bool {
        // What GitHub says of a GraphQL query that runs too long or takes too
        // many resources, under a status of 200, 502 or 504. It may come with
        // part of the answer.
        let gave_up = |said: &str| {
            [
                "Something went wrong while executing your query",
                "couldn't respond to your request in time",
                "Resource limits for this query exceeded",
            ]
            .iter()
            .any(|message| said.contains(message))
        };
        let status = |stdout: &[u8]| {
            let headers = &stdout[..stdout.len() - graphql_body(stdout).len()];
            http_status(headers).is_some_and(|status| (500..600).contains(&status))
        };
        if self.rate_limit().is_some() {
            return false;
        }
        match self {
            Self::Process(failure) => {
                failure.kind == ProcessFailureKind::TimedOut
                    || status(&failure.stdout)
                    || gave_up(&String::from_utf8_lossy(&failure.stderr))
            }
            Self::InvalidResponse { source, process } => {
                status(&process.stdout) || source.is_unanswered()
            }
            Self::Inspection(message) => gave_up(message),
            _ => false,
        }
    }

    pub fn rate_limit(&self) -> Option<polling::RateLimit> {
        match self {
            Self::RateLimited { limit } => Some(limit.clone()),
            Self::InvalidResponse { source, process } => source.rate_limit().or_else(|| {
                classify_failure(&process.stdout, &process.stderr, &polling::resource())
            }),
            Self::Process(failure) => {
                classify_failure(&failure.stdout, &failure.stderr, &polling::resource())
                    .or_else(|| polling::classify(&failure.message, polling::now()))
            }
            // They quote names, which can say anything.
            Self::Renamed(_) | Self::Validation(_) => None,
            _ => polling::classify(&self.to_string(), polling::now()),
        }
    }
}

/// Authority to mutate is the repository identity established by the last
/// completed successful refresh. It therefore survives an in-flight refresh,
/// which `Loading` carries forward, and is revoked only by a completed refresh
/// that reports the repository unauthenticated, unassociated or unreadable.
/// An unreadable one names no repository, so it opens no new mutation, but a
/// pull request form already open may still create in the one it was opened
/// for, as long as that is the last one known.
/// Cached presentation rows deliberately live outside this value and cannot
/// supply a repository to a mutation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum GitHubAvailability {
    MissingCli,
    UnsupportedCli,
    Unauthenticated,
    NotAssociated,
    Loading {
        confirmed: Option<GitHubRepoKey>,
    },
    Ready {
        repository_key: GitHubRepoKey,
        pull_requests: Vec<(PullRequest, Vec<PullRequestCheck>)>,
        /// When and as whom they were read, when both are known.
        read: Option<crate::work::Read>,
    },
    RateLimited {
        limit: polling::RateLimit,
    },
    /// The connection to the daemon or remote device was lost, timed out, or
    /// reached a daemon that is stopping or updating before GitHub could be
    /// read.
    DeviceDisconnected {
        detail: String,
    },
    Failed {
        detail: String,
    },
}

impl GitHubAvailability {
    pub fn refresh_succeeded(&self) -> bool {
        !matches!(
            self,
            Self::Failed { .. } | Self::DeviceDisconnected { .. } | Self::RateLimited { .. }
        )
    }

    /// Whether the read failed for want of a connection, before GitHub was
    /// asked anything.
    pub fn is_out_of_reach(&self) -> bool {
        match self {
            Self::DeviceDisconnected { .. } => true,
            Self::Failed { detail } => is_connection_failure(detail),
            _ => false,
        }
    }

    /// Whether nothing can be read from GitHub until gh is installed,
    /// upgraded or signed in.
    pub fn needs_setup(&self) -> bool {
        matches!(
            self,
            Self::MissingCli | Self::UnsupportedCli | Self::Unauthenticated
        )
    }

    pub fn guidance(&self) -> String {
        match self {
            Self::MissingCli => {
                "GitHub CLI isn't installed. Get it from https://cli.github.com, then sign in with gh auth login.".into()
            }
            Self::UnsupportedCli => {
                "Your GitHub CLI is too old for cagents. Update it from https://cli.github.com.".into()
            }
            Self::Unauthenticated => {
                "GitHub CLI is not signed in. Run gh auth login in a terminal.".into()
            }
            Self::NotAssociated => {
                "This repository has no supported GitHub remote. Add a GitHub remote to browse pull requests.".into()
            }
            Self::Loading { .. } => "Connecting to GitHub…".into(),
            Self::RateLimited { limit } => limit.to_string(),
            Self::DeviceDisconnected { .. } => DEVICE_TRANSPORT_UNAVAILABLE.into(),
            Self::Failed { detail } if is_connection_failure(detail) => {
                format!("Could not connect to GitHub: {detail}. Check your connection and try again.")
            }
            Self::Failed { detail } if is_access_refusal(detail) => {
                format!("GitHub CLI couldn't read this repository: {detail}. Check your access with gh auth status.")
            }
            Self::Failed { detail } => {
                format!("GitHub couldn't be read: {detail}. cagents will try again.")
            }
            Self::Ready { .. } => self.label().into(),
        }
    }
    pub fn repository_key(&self) -> Option<&GitHubRepoKey> {
        match self {
            Self::Ready { repository_key, .. } => Some(repository_key),
            Self::Loading { confirmed } => confirmed.as_ref(),
            _ => None,
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            Self::MissingCli => "Install GitHub CLI from cli.github.com.",
            Self::UnsupportedCli => "Update GitHub CLI from cli.github.com.",
            Self::Unauthenticated => "Sign in with gh auth login.",
            Self::NotAssociated => "Add a GitHub remote to browse pull requests.",
            Self::Loading { .. } => "Refreshing GitHub.",
            Self::Ready { pull_requests, .. } if pull_requests.is_empty() => {
                "GitHub is up to date; no open pull requests."
            }
            Self::Ready { .. } => "GitHub is up to date.",
            Self::RateLimited { .. } => "GitHub rate limit reached. Waiting until reset.",
            Self::DeviceDisconnected { .. } => DEVICE_TRANSPORT_UNAVAILABLE,
            Self::Failed { detail } if is_connection_failure(detail) => {
                "Could not connect to GitHub. Check your connection and try again."
            }
            Self::Failed { detail } if is_access_refusal(detail) => {
                "GitHub CLI couldn't read this repository. Check your access with gh auth status."
            }
            Self::Failed { .. } => "GitHub couldn't be read. cagents will try again.",
        }
    }

    /// Why a repository on GitHub offers no new pull requests, for the person
    /// to fix or wait out.
    pub fn refusal(&self) -> Option<&'static str> {
        match self {
            Self::MissingCli
            | Self::UnsupportedCli
            | Self::Unauthenticated
            | Self::RateLimited { .. }
            | Self::DeviceDisconnected { .. }
            | Self::Failed { .. } => Some(self.label()),
            Self::NotAssociated | Self::Loading { .. } | Self::Ready { .. } => None,
        }
    }

    /// A listing as the sidebar shows it, each pull request with its checks.
    pub fn ready(repository_key: GitHubRepoKey, listed: SidebarListing) -> Self {
        Self::Ready {
            repository_key,
            pull_requests: listed
                .pull_requests
                .into_iter()
                .map(|pull_request| {
                    let checks = pull_request.check_summaries();
                    (pull_request, checks)
                })
                .collect(),
            read: listed.read,
        }
    }

    pub fn from_error(error: GitHubError) -> Self {
        if let Some(limit) = error.rate_limit() {
            return Self::RateLimited { limit };
        }
        match error {
            GitHubError::UnsupportedAuthStatus { .. } => Self::UnsupportedCli,
            GitHubError::Process(failure) if failure.kind == ProcessFailureKind::Spawn => {
                Self::MissingCli
            }
            GitHubError::Process(failure) if failure.exit_code == Some(4) => Self::Unauthenticated,
            GitHubError::AuthenticationRequired { .. } | GitHubError::NoActiveAccount(_) => {
                Self::Unauthenticated
            }
            GitHubError::InvalidResponse { source, .. } => Self::from_error(*source),
            error => Self::Failed {
                detail: error.to_string(),
            },
        }
    }
}

/// A syntactically valid GitHub-shaped remote identity. Forge support for
/// non-public hosts must additionally be established by gh's configured hosts.
pub fn remote_repository_key(remote: &str) -> Option<GitHubRepoKey> {
    repository_key_from_url(&remote_url(remote)?)
}

fn remote_url(remote: &str) -> Option<Url> {
    if remote.contains("://") {
        Url::parse(remote).ok()
    } else {
        let (authority, path) = remote.split_once(':')?;
        if authority.contains('/') {
            return None;
        }
        Url::parse(&format!("ssh://{authority}/{path}")).ok()
    }
}

/// Where a remote's `address` says who signs in, with the `@` after it.
fn sign_in(address: &str) -> Option<std::ops::Range<usize>> {
    let Some((scheme, after)) = address.split_once("://") else {
        // `user@host:path`, or a path on this computer.
        let (host, _) = address.split_once(':')?;
        let at = host.rfind('@').filter(|_| !host.contains('/'))?;
        return Some(0..at + 1);
    };
    let scheme = transport(scheme);
    if scheme.eq_ignore_ascii_case("file") {
        return None;
    }
    let rest = after.trim_start_matches('/');
    let start = address.len() - rest.len();
    let host_ends = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let at = rest[..host_ends].rfind('@').or_else(|| {
        // A password with one of those in it leaves an address nothing can
        // read.
        (!is_ssh(scheme) && Url::parse(address).is_err())
            .then(|| rest.rfind('@'))
            .flatten()
    })?;
    Some(start..start + at + 1)
}

/// What carries an address of `scheme`: `https` for `helper::https`.
fn transport(scheme: &str) -> &str {
    scheme.rsplit(':').next().unwrap_or(scheme)
}

fn is_ssh(scheme: &str) -> bool {
    ["ssh", "git+ssh", "ssh+git"]
        .iter()
        .any(|ssh| scheme.eq_ignore_ascii_case(ssh))
}

/// A remote's `address` without what signs in there; any other is returned as
/// it is. SSH's login stays without its password: like the host, it says
/// which of its settings apply, and signs nobody in.
pub fn address_without_credentials(mut address: String) -> String {
    let Some(mut part) = sign_in(&address) else {
        return address;
    };
    let over_ssh = address
        .split_once("://")
        .is_none_or(|(scheme, _)| is_ssh(transport(scheme)));
    if over_ssh {
        let Some(login) = address[part.clone()].find(':') else {
            return address;
        };
        part = part.start + login..part.end - 1;
    }
    address.replace_range(part, "");
    address
}

/// A remote's `address` as a person is shown it, without what signs in there.
pub fn shown_address(address: &str) -> String {
    let mut address = address.to_owned();
    if let Some(part) = sign_in(&address) {
        address.replace_range(part, "");
    }
    if let Some(key) = remote_repository_key(&address) {
        return key.gh_selector();
    }
    if !address.contains("://") {
        return address;
    }
    let Ok(url) = Url::parse(&address) else {
        return "an address that can't be read".into();
    };
    let port = url
        .port()
        .map(|port| format!(":{port}"))
        .unwrap_or_default();
    format!("{}{port}{}", url.host_str().unwrap_or_default(), url.path())
}

fn repository_key_from_url(parsed: &Url) -> Option<GitHubRepoKey> {
    if !matches!(parsed.scheme(), "https" | "ssh") {
        return None;
    }
    let mut path = parsed.path().trim_matches('/').split('/');
    let (owner, repository) = (path.next()?, path.next()?);
    if path.next().is_some() {
        return None;
    }
    GitHubRepoKey::new(parsed.host_str()?, parsed.port(), owner, repository).ok()
}

/// The remote whose fetch URL names `key`, preferring `origin` when several
/// do. Pull request refs are fetched from it, so the choice must be the
/// repository GitHub's own numbers belong to rather than a fork of it.
pub fn remote_for_repository(
    remotes: &[crate::git::RemoteRecord],
    key: &GitHubRepoKey,
) -> Option<String> {
    preferred_remote(remotes.iter().filter(|remote| {
        remote
            .fetch_url
            .as_deref()
            .and_then(remote_repository_key)
            .is_some_and(|candidate| candidate.same_repository(key))
    }))
}

fn preferred_remote<'a>(
    matching: impl Iterator<Item = &'a crate::git::RemoteRecord>,
) -> Option<String> {
    crate::git::preferred_remote_name(matching.map(|remote| remote.name.as_str()))
        .map(str::to_owned)
}

pub(crate) fn review_aliases<'a>(
    remotes: &'a [crate::git::RemoteRecord],
    key: &'a GitHubRepoKey,
) -> impl Iterator<Item = (&'a crate::git::RemoteRecord, Url)> + 'a {
    remotes.iter().filter_map(|remote| {
        let url = remote_url(remote.fetch_url.as_deref()?)?;
        let candidate = repository_key_from_url(&url)?;
        (url.scheme() == "ssh"
            && !candidate.host.eq_ignore_ascii_case(&key.host)
            && candidate.owner.eq_ignore_ascii_case(&key.owner)
            && candidate.name.eq_ignore_ascii_case(&key.name))
        .then_some((remote, url))
    })
}

/// Whether `address` can be `key`'s repository under a host that SSH's own
/// configuration names, as `git@work:owner/repo` is.
pub fn is_ssh_alias(address: &str, key: &GitHubRepoKey) -> bool {
    let Some(url) = remote_url(address).filter(|url| url.scheme() == "ssh") else {
        return false;
    };
    repository_key_from_url(&url).is_some_and(|candidate| {
        !candidate.host.eq_ignore_ascii_case(&key.host)
            && !OTHER_FORGES.contains(&candidate.host.as_str())
            && candidate.owner.eq_ignore_ascii_case(&key.owner)
            && candidate.name.eq_ignore_ascii_case(&key.name)
    })
}

/// Whether checking the effective SSH hostname could identify the fetch remote.
pub fn has_review_alias_candidate(
    remotes: &[crate::git::RemoteRecord],
    key: &GitHubRepoKey,
) -> bool {
    review_aliases(remotes, key).next().is_some()
}

impl<E: ProcessExecutor> GitHubService<E> {
    fn with_host_scope<T>(&self, host: &str, read: impl FnOnce() -> T) -> T {
        if polling::current_scope().is_some() {
            return read();
        }
        // Service reads run on workers. The UI's ready() only consults the
        // binding installed here, never credential files or keyring services.
        match crate::github_status::credential_fingerprint() {
            Ok(scope) => {
                polling::bind_scope(host, &scope);
                polling::with_scope(&scope, read)
            }
            Err(_) => read(),
        }
    }

    fn with_transport_scope<T>(&self, host: &str, resource: &str, read: impl FnOnce() -> T) -> T {
        self.with_host_scope(host, || {
            polling::with_resource(resource, || {
                // Before admission: a limit another process met refuses
                // this read as the process's own would.
                polling::adopt_shared(host);
                read()
            })
        })
    }

    /// Public GitHub or an enterprise host already known to gh. Arbitrary HTTPS
    /// remotes are not evidence that a repository belongs to GitHub, and one on
    /// a public host of another kind doesn't need gh to say so. An SSH remote
    /// is of the host `checkout`'s SSH configuration takes it to.
    pub fn has_associated_remote(
        &self,
        checkout: &Path,
        remotes: &[crate::git::RemoteRecord],
        cancellation: &CancellationToken,
    ) -> Result<bool, GitHubError> {
        let keys: Vec<_> = remotes
            .iter()
            .filter_map(|remote| remote.fetch_url.as_deref())
            .filter_map(|url| self.remote_repository(checkout, url, cancellation))
            .filter(|key| !OTHER_FORGES.contains(&key.host.as_str()))
            .collect();
        let Some(host) = keys.first().map(|key| key.authority()) else {
            return Ok(false);
        };
        self.with_transport_scope(&host, "core", || {
            if keys.iter().any(|key| key.host == "github.com") {
                return Ok(true);
            }
            // One host's rate limit can't refuse a question about several.
            let authority = keys
                .iter()
                .all(|key| key.authority() == host)
                .then_some(&host);
            if let Some(limit) = authority.and_then(|authority| polling::rate_limit(authority)) {
                return Err(GitHubError::RateLimited { limit });
            }
            let mut command = self.gh_command(["auth", "status", "--json", "hosts"]);
            if let Some(authority) = authority {
                command
                    .arguments
                    .extend(["--hostname".into(), authority.into()]);
            }
            let output = self.execute(&command, cancellation)?;
            if !output.success
                && let Some(limit) = polling::classify(
                    &format!(
                        "{}\n{}",
                        String::from_utf8_lossy(&output.stdout),
                        String::from_utf8_lossy(&output.stderr)
                    ),
                    polling::now(),
                )
            {
                let error = GitHubError::RateLimited { limit };
                if let Some(authority) = authority {
                    polling::failed(authority, &error);
                }
                return Err(error);
            }
            require_auth_status_json(&output, &self.gh)?;
            // gh can return a failing auth exit status while still reporting known
            // accounts as JSON; those hosts remain associated but cannot authorize.
            let envelope: GhAuthEnvelope = parse_json(&output.stdout)?;
            Ok(keys
                .iter()
                .any(|key| envelope.hosts.contains_key(&key.authority())))
        })
    }

    // gh selects the repository during discovery. A quota observed for one
    // candidate cannot refuse a different authority before that selection.
    fn check_remote_rate_limits(remotes: &[crate::git::RemoteRecord]) -> Result<(), GitHubError> {
        if let Some(limit) = unambiguous_remote_authority(remotes)
            .and_then(|authority| polling::rate_limit(&authority))
        {
            return Err(GitHubError::RateLimited { limit });
        }
        Ok(())
    }
}

fn unambiguous_remote_authority(remotes: &[crate::git::RemoteRecord]) -> Option<String> {
    let mut authorities = remotes
        .iter()
        .filter_map(|remote| remote.fetch_url.as_deref())
        .filter_map(remote_repository_key)
        .map(|key| key.authority());
    let first = authorities.next()?;
    authorities
        .all(|authority| authority == first)
        .then_some(first)
}

fn command_resource(command: &CommandSpec) -> &'static str {
    let args = &command.arguments;
    match args.first().and_then(|arg| arg.to_str()) {
        Some("auth") => "core",
        Some("api") if args.iter().any(|arg| arg == "graphql") => "graphql",
        Some("api")
            if args
                .iter()
                .filter_map(|arg| arg.to_str())
                .any(|arg| arg.starts_with("search/") || arg.starts_with("/search/")) =>
        {
            "search"
        }
        Some("api") => "core",
        _ => "graphql",
    }
}

#[derive(Debug, Deserialize)]
struct GhAuthEnvelope {
    hosts: BTreeMap<String, Vec<GhAuthAccount>>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GhAuthAccount {
    state: String,
    active: bool,
    host: String,
    #[serde(default)]
    login: Option<String>,
    #[serde(default)]
    scopes: Option<String>,
    #[serde(default)]
    git_protocol: Option<String>,
    /// Why gh couldn't check the account, where it couldn't.
    #[serde(default)]
    error: Option<String>,
}
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RepositoryEnvelope {
    name_with_owner: String,
    url: Url,
}

#[derive(Clone)]
pub struct GitHubService<E = SystemProcessExecutor> {
    gh: PathBuf,
    executor: Arc<E>,
}

impl GitHubService<SystemProcessExecutor> {
    pub fn system(gh: impl Into<PathBuf>) -> Self {
        Self::new(gh, Arc::new(SystemProcessExecutor))
    }
}

impl<E: ProcessExecutor> GitHubService<E> {
    pub fn new(gh: impl Into<PathBuf>, executor: Arc<E>) -> Self {
        Self {
            gh: gh.into(),
            executor,
        }
    }

    pub fn auth_status_command(&self, repository: &GitHubRepoKey) -> CommandSpec {
        let authority = repository.authority();
        self.gh_command([
            "auth",
            "status",
            "--active",
            "--hostname",
            authority.as_str(),
            "--json",
            "hosts",
        ])
    }
    pub fn resolve_repository_command(&self, repository: &Path) -> CommandSpec {
        self.gh_command(["repo", "view", "--json", "nameWithOwner,url"])
            .cwd(repository)
            .output_limits(64 * 1024, 64 * 1024)
    }

    pub fn list_command(&self, request: &ListPullRequestsRequest) -> CommandSpec {
        self.gh_command([
            OsString::from("pr"),
            OsString::from("list"),
            OsString::from("-R"),
            request.repository.gh_selector().into(),
            OsString::from("--state"),
            request.state.as_str().into(),
            OsString::from("--limit"),
            request.limit.clamp(1, 200).to_string().into(),
            OsString::from("--json"),
            PR_LIST_FIELDS.into(),
        ])
    }

    pub fn view_command(&self, key: &PullRequestKey) -> CommandSpec {
        self.gh_command([
            OsString::from("pr"),
            OsString::from("view"),
            key.number.to_string().into(),
            OsString::from("-R"),
            key.repository.gh_selector().into(),
            OsString::from("--json"),
            PR_VIEW_FIELDS.into(),
        ])
    }

    pub fn create_command(
        &self,
        request: &CreatePullRequestRequest,
    ) -> Result<CommandSpec, GitHubValidationError> {
        request.validate()?;
        let mut command = self
            .gh_command([
                OsString::from("pr"),
                OsString::from("create"),
                OsString::from("-R"),
                request.repository.gh_selector().into(),
                OsString::from("--base"),
                request.base.clone().into(),
                OsString::from("--head"),
                request.head.clone().into(),
                OsString::from("--title"),
                request.title.clone().into(),
                OsString::from("--body-file"),
                OsString::from("-"),
            ])
            .stdin(request.body.as_bytes().to_vec());
        if request.draft {
            command.arguments.push("--draft".into());
        }
        for label in &request.labels {
            command.arguments.push("--label".into());
            command.arguments.push(label.into());
        }
        for reviewer in &request.reviewers {
            command.arguments.push("--reviewer".into());
            command.arguments.push(reviewer.into());
        }
        Ok(command)
    }

    pub fn resolve_repository(
        &self,
        repository: &Path,
        remotes: &[crate::git::RemoteRecord],
        cancellation: &CancellationToken,
    ) -> Result<GitHubRepoKey, GitHubError> {
        let host = remotes
            .iter()
            .filter_map(|remote| remote.fetch_url.as_deref())
            .find_map(remote_repository_key)
            .map_or_else(|| "github.com".into(), |key| key.authority());
        self.with_transport_scope(&host, "graphql", || {
            Self::check_remote_rate_limits(remotes)?;
            let result = self.resolve_repository_inner(repository, cancellation);
            if let Err(error) = &result
                && let Some(authority) = unambiguous_remote_authority(remotes)
            {
                polling::failed(&authority, error);
            }
            result
        })
    }

    fn resolve_repository_inner(
        &self,
        repository: &Path,
        cancellation: &CancellationToken,
    ) -> Result<GitHubRepoKey, GitHubError> {
        let command = self.resolve_repository_command(repository);
        let output = self.execute(&command, cancellation)?;
        if !output.success {
            return Err(output.require_success(&self.gh).unwrap_err().into());
        }
        let envelope: RepositoryEnvelope = parse_json(&output.stdout)?;
        if envelope.url.scheme() != "https" || envelope.url.username() != "" {
            return Err(GitHubValidationError::InvalidHost(envelope.url.to_string()).into());
        }
        let (owner, name) = envelope.name_with_owner.split_once('/').ok_or_else(|| {
            GitHubValidationError::InvalidRepository {
                owner: envelope.name_with_owner.clone(),
                name: String::new(),
            }
        })?;
        GitHubRepoKey::new(
            envelope
                .url
                .host_str()
                .ok_or_else(|| GitHubValidationError::InvalidHost(envelope.url.to_string()))?,
            envelope.url.port(),
            owner,
            name,
        )
        .map_err(Into::into)
    }

    pub fn auth_status(
        &self,
        repository: &GitHubRepoKey,
        cancellation: &CancellationToken,
    ) -> Result<GhAuthStatus, GitHubError> {
        self.with_transport_scope(&repository.authority(), "core", || {
            let command = self.auth_status_command(repository);
            repository.validate()?;
            if let Some(limit) = polling::rate_limit(&repository.authority()) {
                return Err(GitHubError::RateLimited { limit });
            }
            let result = (|| {
                let output = self.execute(&command, cancellation)?;
                require_auth_status_json(&output, &self.gh)?;
                let output = self.checked_output(output, repository)?;
                attach_process(
                    parse_auth_status(&output.stdout, &repository.authority()),
                    &output,
                )
            })();
            if let Err(error) = &result {
                polling::failed(&repository.authority(), error);
            }
            result
        })
    }

    pub fn list(
        &self,
        request: &ListPullRequestsRequest,
        cancellation: &CancellationToken,
    ) -> Result<Vec<PullRequest>, GitHubError> {
        let command = self.list_command(request);
        let started_at = polling::now();
        let output = self.run_checked(&command, &request.repository, cancellation)?;
        let pull_requests = attach_process(
            parse_pull_request_list(&output.stdout, &request.repository),
            &output,
        )?;
        record_discovered_pull_requests(
            &request.repository,
            &pull_requests,
            started_at,
            cancellation,
        );
        Ok(pull_requests)
    }

    pub fn view(
        &self,
        key: &PullRequestKey,
        cancellation: &CancellationToken,
    ) -> Result<PullRequest, GitHubError> {
        key.validate()?;
        let command = self.view_command(key);
        let started_at = polling::now();
        let output = self.run_checked(&command, &key.repository, cancellation)?;
        let pull_request =
            attach_process(parse_pull_request(&output.stdout, &key.repository), &output)?;
        if pull_request.number != key.number {
            return Err(GitHubError::InvalidResponse {
                source: Box::new(
                    GitHubValidationError::InvalidPullRequestUrl(pull_request.url.to_string())
                        .into(),
                ),
                process: output,
            });
        }
        record_discovered_pull_requests(&key.repository, [&pull_request], started_at, cancellation);
        Ok(pull_request)
    }

    fn graphql_command(
        &self,
        repository: &GitHubRepoKey,
        query: &str,
        variables: Vec<(&str, GraphQlValue)>,
    ) -> CommandSpec {
        let mut command = self.gh_command([
            OsString::from("api"),
            "graphql".into(),
            "--include".into(),
            "--hostname".into(),
            repository.authority().into(),
            "-f".into(),
            format!("query={query}").into(),
        ]);
        for (name, value) in variables {
            // `-f` always sends a string; `-F` converts a bare number or
            // boolean to the JSON scalar GraphQL requires for `Int!`/`Boolean!`.
            let (flag, value) = match value {
                GraphQlValue::String(value) => ("-f", value),
                GraphQlValue::Int(value) => ("-F", value.to_string()),
                GraphQlValue::Bool(value) => ("-F", value.to_string()),
            };
            command
                .arguments
                .extend([OsString::from(flag), format!("{name}={value}").into()]);
        }
        command
    }

    fn graphql(
        &self,
        repository: &GitHubRepoKey,
        query: &str,
        variables: Vec<(&str, GraphQlValue)>,
        cancellation: &CancellationToken,
    ) -> Result<serde_json::Value, GitHubError> {
        self.graphql_within(repository, query, variables, None, cancellation)
    }

    /// As [`Self::graphql`], taking at most `timeout` rather than the default.
    fn graphql_within(
        &self,
        repository: &GitHubRepoKey,
        query: &str,
        variables: Vec<(&str, GraphQlValue)>,
        timeout: Option<Duration>,
        cancellation: &CancellationToken,
    ) -> Result<serde_json::Value, GitHubError> {
        self.with_transport_scope(&repository.authority(), "graphql", || {
            let mut command = self.graphql_command(repository, query, variables);
            if let Some(timeout) = timeout {
                command = command.timeout(timeout);
            }
            let output = self.run_checked(&command, repository, cancellation)?;
            let result = attach_process(parse_graphql(&output.stdout), &output);
            if let Err(error) = &result {
                polling::failed(&repository.authority(), error);
            }
            result
        })
    }

    /// Like [`Self::graphql`], but a response whose only errors are
    /// `NOT_FOUND` is an answer: the missing objects are `null` in its data.
    pub(crate) fn graphql_allowing_not_found(
        &self,
        repository: &GitHubRepoKey,
        query: &str,
        variables: Vec<(&str, GraphQlValue)>,
        cancellation: &CancellationToken,
        read: GraphQlRead,
    ) -> Result<serde_json::Value, GitHubError> {
        self.with_transport_scope(&repository.authority(), "graphql", || {
            repository.validate()?;
            if let Some(limit) = polling::rate_limit(&repository.authority()) {
                return Err(GitHubError::RateLimited { limit });
            }
            let mut command = self.graphql_command(repository, query, variables);
            if let Some(timeout) = read.timeout {
                command = command.timeout(timeout);
            }
            let output = self
                .execute(&command, cancellation)
                .map_err(GitHubError::from);
            if let Ok(output) = &output
                && !output.success
                && let Some(data) =
                    not_found_data(graphql_body(&output.stdout), read.repository_may_be_missing)
            {
                // The answer is complete, but its headers can still exhaust the
                // host's quota, exactly as for a successful request.
                let headers =
                    &output.stdout[..output.stdout.len() - graphql_body(&output.stdout).len()];
                polling::observed(&repository.authority(), headers);
                match polling::classify(&String::from_utf8_lossy(headers), polling::now()) {
                    Some(limit) => polling::failed(
                        &repository.authority(),
                        &GitHubError::RateLimited { limit },
                    ),
                    None => polling::succeeded(&repository.authority()),
                }
                return Ok(data);
            }
            let output = charge_host(
                repository,
                output.and_then(|output| self.checked_output(output, repository)),
            )?;
            let result = attach_process(parse_graphql(&output.stdout), &output);
            if let Err(error) = &result {
                polling::failed(&repository.authority(), error);
            }
            result
        })
    }

    /// Like [`Self::graphql`], for a request about several things at once: the
    /// errors GitHub gave beside its data are returned with it, for the caller
    /// to tell by their `path` which answers they leave incomplete.
    fn graphql_with_errors(
        &self,
        repository: &GitHubRepoKey,
        query: &str,
        variables: Vec<(&str, GraphQlValue)>,
        timeout: Duration,
        cancellation: &CancellationToken,
    ) -> Result<(serde_json::Value, Vec<serde_json::Value>), GitHubError> {
        self.with_transport_scope(&repository.authority(), "graphql", || {
            let authority = repository.authority();
            repository.validate()?;
            if let Some(limit) = polling::rate_limit(&authority) {
                return Err(GitHubError::RateLimited { limit });
            }
            let command = self
                .graphql_command(repository, query, variables)
                .timeout(timeout);
            let output = self
                .execute(&command, cancellation)
                .map_err(GitHubError::from);
            if let Ok(output) = &output
                && let Some((data, errors)) = partial_data(graphql_body(&output.stdout))
            {
                let headers =
                    &output.stdout[..output.stdout.len() - graphql_body(&output.stdout).len()];
                polling::observed(&authority, headers);
                let headers = String::from_utf8_lossy(headers);
                // Titles in the data can say anything; only errors and headers
                // speak of a limit.
                let refused = errors
                    .iter()
                    .any(|error| polling::classify(&error.to_string(), polling::now()).is_some());
                let said = if refused {
                    format!("{headers}\n{}", serde_json::Value::from(errors.clone()))
                } else {
                    headers.into_owned()
                };
                match polling::classify(&said, polling::now()) {
                    Some(limit) => {
                        let error = GitHubError::RateLimited { limit };
                        polling::failed(&authority, &error);
                        if refused {
                            return Err(error);
                        }
                    }
                    None => polling::succeeded(&authority),
                }
                return Ok((data, errors));
            }
            let output = charge_host(
                repository,
                output.and_then(|output| self.checked_output(output, repository)),
            )?;
            let result = attach_process(parse_graphql(&output.stdout), &output);
            if let Err(error) = &result {
                polling::failed(&authority, error);
            }
            result.map(|data| (data, Vec::new()))
        })
    }

    fn pull_request_variables(key: &PullRequestKey) -> Vec<(&'static str, GraphQlValue)> {
        vec![
            ("owner", key.repository.owner.as_str().into()),
            ("name", key.repository.name.as_str().into()),
            ("number", GraphQlValue::Int(key.number as i64)),
        ]
    }

    /// The pull request's review threads, in the order GitHub lists them.
    pub fn conversation(
        &self,
        key: &PullRequestKey,
        cancellation: &CancellationToken,
    ) -> Result<PullRequestConversation, GitHubError> {
        key.validate()?;
        let mut result = PullRequestConversation::default();
        let query = format!(
            "query($owner:String!,$name:String!,$number:Int!,$cursor:String){{viewer{{login}} repository(owner:$owner,name:$name){{pullRequest(number:$number){{reviewThreads(first:50,after:$cursor){{nodes{{{REVIEW_THREAD_FIELDS}}} pageInfo{{hasNextPage endCursor}}}}}}}}}}"
        );
        let mut cursor: Option<String> = None;
        for page in 1..=REVIEW_THREAD_PAGES {
            let mut variables = Self::pull_request_variables(key);
            if let Some(cursor) = &cursor {
                variables.push(("cursor", cursor.as_str().into()));
            }
            let data = self.graphql(&key.repository, &query, variables, cancellation)?;
            if let Some(viewer) = data
                .pointer("/viewer/login")
                .and_then(serde_json::Value::as_str)
                && result.viewer.get_or_insert_with(|| viewer.to_owned()) != viewer
            {
                return Err(GitHubError::Inspection(
                    "The GitHub account changed while the discussion was read.".into(),
                ));
            }
            let connection: Connection<ReviewThreadPage> = decode_value(
                data.pointer("/repository/pullRequest/reviewThreads")
                    .ok_or_else(|| {
                        GitHubError::Inspection(
                            "GitHub returned no pull request conversation.".into(),
                        )
                    })?,
            )?;
            for mut thread in connection.nodes {
                let mut comments = std::mem::take(&mut thread.comments.nodes);
                let mut truncated = thread.comments.page_info.has_next_page;
                if truncated {
                    let cursor = next_cursor(&thread.comments.page_info, None)?;
                    let data = self.graphql(
                        &key.repository,
                        &format!(
                            "query($id:ID!,$cursor:String!){{node(id:$id){{... on PullRequestReviewThread{{comments(first:50,after:$cursor){{nodes{{{REVIEW_COMMENT_FIELDS}}} pageInfo{{hasNextPage endCursor}}}}}}}}}}"
                        ),
                        vec![
                            ("id", thread.id.as_str().into()),
                            ("cursor", cursor.into()),
                        ],
                        cancellation,
                    )?;
                    let more: Connection<PullRequestComment> =
                        decode_value(data.pointer("/node/comments").ok_or_else(|| {
                            GitHubError::Inspection("GitHub returned no review thread.".into())
                        })?)?;
                    truncated = more.page_info.has_next_page;
                    comments.extend(more.nodes);
                }
                result.threads.push(thread.into_thread(comments, truncated));
            }
            let info = connection.page_info;
            if !info.has_next_page {
                break;
            }
            if page == REVIEW_THREAD_PAGES {
                result.truncated = true;
                result.threads_truncated = true;
                break;
            }
            cursor = Some(next_cursor(&info, cursor.as_deref())?);
        }
        Ok(result)
    }

    /// Creates a pull request. When GitHub's answer is lost, the branch's pull
    /// requests are read to find what became of it, so the outcome is unknown
    /// only if they can't be read either.
    pub fn create(
        &self,
        request: &CreatePullRequestRequest,
        cancellation: &CancellationToken,
    ) -> Result<PullRequestCreationOutcome, GitHubError> {
        request.validate()?;
        if let Some(earlier) = &request.unanswered {
            match self.earlier_creation(request, earlier, cancellation) {
                Ok(Some(found)) => return Ok(found),
                Ok(None) => {}
                Err(failure) => {
                    return Ok(PullRequestCreationOutcome::OutcomeUnknown { failure });
                }
            }
        }
        let sent_at = polling::now();
        match self.send_creation(request, cancellation)? {
            PullRequestCreationOutcome::OutcomeUnknown { failure } => {
                Ok(self.settle_creation(request, sent_at, failure, cancellation))
            }
            outcome => Ok(outcome),
        }
    }

    /// Asks GitHub for a pull request once.
    fn send_creation(
        &self,
        request: &CreatePullRequestRequest,
        cancellation: &CancellationToken,
    ) -> Result<PullRequestCreationOutcome, GitHubError> {
        self.with_transport_scope(&request.repository.authority(), "graphql", || {
            if let Some(limit) = polling::rate_limit(&request.repository.authority()) {
                return Err(GitHubError::RateLimited { limit });
            }
            let command = self.create_command(request)?;
            let output = match self.execute(&command, cancellation) {
                Ok(output) => output,
                Err(failure) if failure.started => {
                    return Ok(PullRequestCreationOutcome::OutcomeUnknown { failure });
                }
                Err(failure) => {
                    return Ok(PullRequestCreationOutcome::NotCreated {
                        failure,
                        existing: None,
                    });
                }
            };
            if !output.success {
                let failure = output.require_success(&self.gh).unwrap_err();
                let refusal = CreationRefusal::of(&failure);
                return Ok(if failure.exit_code == Some(4) || refusal.is_some() {
                    let existing = match refusal {
                        Some(CreationRefusal::AlreadyOpen { url: Some(url) }) => {
                            self.view_existing(&url, &request.repository)
                        }
                        _ => None,
                    };
                    PullRequestCreationOutcome::NotCreated { failure, existing }
                } else {
                    PullRequestCreationOutcome::OutcomeUnknown { failure }
                });
            }

            let url = match parse_created_url(&output.stdout, &request.repository) {
                Ok(url) => url,
                Err(error) => {
                    return Ok(PullRequestCreationOutcome::OutcomeUnknown {
                        failure: parse_warning(&self.gh, output, error.to_string()),
                    });
                }
            };
            let number = pull_request_number(&url, &request.repository)?;
            let key = PullRequestKey::new(request.repository.clone(), number)?;
            // A successful URL is authoritative. Normalization is best-effort and uses
            // a fresh token so cancellation after the external mutation cannot erase a
            // known successful result.
            let normalization_token = CancellationToken::new();
            let view = self.view_command(&key);
            let started_at = polling::now();
            let (pull_request, normalization_warning) =
                match self.execute(&view, &normalization_token) {
                    Ok(output) if output.success => {
                        match parse_pull_request(&output.stdout, &request.repository) {
                            Ok(pull_request) if pull_request.number == key.number => {
                                record_discovered_pull_requests(
                                    &request.repository,
                                    [&pull_request],
                                    started_at,
                                    &normalization_token,
                                );
                                (Some(pull_request), None)
                            }
                            Ok(pull_request) => (
                                None,
                                Some(parse_warning(
                                    &self.gh,
                                    output,
                                    format!(
                                        "gh normalized pull request {}, expected {}",
                                        pull_request.number, key.number
                                    ),
                                )),
                            ),
                            Err(error) => (
                                None,
                                Some(parse_warning(&self.gh, output, error.to_string())),
                            ),
                        }
                    }
                    Ok(output) => (None, Some(output.require_success(&self.gh).unwrap_err())),
                    Err(failure) => (None, Some(failure)),
                };
            Ok(PullRequestCreationOutcome::Created {
                key,
                url,
                pull_request: pull_request.map(Box::new),
                normalization_warning: normalization_warning.map(Box::new),
            })
        })
    }

    /// The pull request gh said is at `url` already. Reading it is best-effort,
    /// with a fresh token as the answer it adds to is known.
    fn view_existing(&self, url: &Url, repository: &GitHubRepoKey) -> Option<Box<PullRequest>> {
        let number = pull_request_number(url, repository).ok()?;
        let key = PullRequestKey::new(repository.clone(), number).ok()?;
        self.view(&key, &CancellationToken::new())
            .ok()
            .map(Box::new)
    }

    /// Every `gh` process goes through here so the concurrency bound holds for
    /// all of them. A permit is held only for the subprocess, never across a
    /// second call, so the pool cannot deadlock on nested acquisition.
    fn execute(
        &self,
        command: &CommandSpec,
        cancellation: &CancellationToken,
    ) -> Result<ProcessOutput, ProcessFailure> {
        self.execute_by(command, None, cancellation)
    }

    /// As [`Self::execute`], starting nothing from `start_by` on: the wait for
    /// a permit has no bound of its own.
    fn execute_by(
        &self,
        command: &CommandSpec,
        start_by: Option<Instant>,
        cancellation: &CancellationToken,
    ) -> Result<ProcessOutput, ProcessFailure> {
        let not_started = |kind, message: &str| ProcessFailure {
            kind,
            program: command.program.clone(),
            exit_code: None,
            signal: None,
            stdout: Vec::new(),
            stderr: Vec::new(),
            message: message.into(),
            started: false,
        };
        let _permit = GH_PERMITS.acquire(cancellation).ok_or_else(|| {
            not_started(
                ProcessFailureKind::Cancelled,
                "operation was cancelled before launch",
            )
        })?;
        if start_by.is_some_and(|start_by| Instant::now() >= start_by) {
            return Err(not_started(
                ProcessFailureKind::Refused,
                "It wasn't sent: GitHub took too long to answer what came before it. Try again.",
            ));
        }
        let output = self.executor.execute(command, cancellation)?;
        // The installed coordinator can refuse before it execs the real gh.
        // This reserved exit/protocol is proof a mutation was not submitted;
        // a timeout or an ordinary gh error retains its existing ambiguity.
        if output.exit_code == Some(75) && output.stderr.starts_with(b"cagents-gh: deferred ") {
            let mut failure = output.require_success(&self.gh).unwrap_err();
            failure.started = false;
            failure.message = String::from_utf8_lossy(&failure.stderr)
                .lines()
                .next()
                .and_then(|line| line.strip_prefix("cagents-gh: deferred "))
                .filter(|reason| !reason.is_empty())
                .unwrap_or("GitHub requests are waiting for local admission")
                .to_owned();
            return Err(failure);
        }
        Ok(output)
    }

    fn run_checked(
        &self,
        command: &CommandSpec,
        repository: &GitHubRepoKey,
        cancellation: &CancellationToken,
    ) -> Result<ProcessOutput, GitHubError> {
        self.run_answered(command, repository, cancellation, |_| false)
    }

    /// As [`Self::run_checked`], where a failure that `answers` says nothing
    /// against the host, and backs off no other read of it.
    fn run_answered(
        &self,
        command: &CommandSpec,
        repository: &GitHubRepoKey,
        cancellation: &CancellationToken,
        answers: impl FnOnce(&GitHubError) -> bool,
    ) -> Result<ProcessOutput, GitHubError> {
        self.with_transport_scope(&repository.authority(), command_resource(command), || {
            repository.validate()?;
            if let Some(limit) = polling::rate_limit(&repository.authority()) {
                return Err(GitHubError::RateLimited { limit });
            }
            let result = self
                .execute(command, cancellation)
                .map_err(GitHubError::from)
                .and_then(|output| self.checked_output(output, repository));
            if result.as_ref().is_err_and(answers) {
                return result;
            }
            charge_host(repository, result)
        })
    }

    fn checked_output(
        &self,
        output: ProcessOutput,
        repository: &GitHubRepoKey,
    ) -> Result<ProcessOutput, GitHubError> {
        if !output.success
            && let Some(limit) =
                classify_failure(&output.stdout, &output.stderr, &polling::resource())
        {
            return Err(GitHubError::RateLimited { limit });
        }
        if output.success {
            let headers =
                &output.stdout[..output.stdout.len() - graphql_body(&output.stdout).len()];
            if let Some(limit) =
                polling::classify(&String::from_utf8_lossy(headers), polling::now())
            {
                polling::failed(&repository.authority(), &GitHubError::RateLimited { limit });
            }
            polling::observed(&repository.authority(), headers);
            Ok(output)
        } else if output.exit_code == Some(4) {
            Err(GitHubError::AuthenticationRequired {
                host: repository.host.clone(),
                failure: Box::new(output.require_success(&self.gh).unwrap_err()),
            })
        } else {
            Err(output.require_success(&self.gh).unwrap_err().into())
        }
    }

    fn gh_command<I, S>(&self, arguments: I) -> CommandSpec
    where
        I: IntoIterator<Item = S>,
        S: Into<OsString>,
    {
        CommandSpec::new(&self.gh)
            .args(arguments)
            .env("GH_PROMPT_DISABLED", "1")
            .env("GH_PAGER", "cat")
            .env("NO_COLOR", "1")
            .env("GH_SPINNER_DISABLED", "1")
            .env("CAGENTS_GH_NONBLOCKING", "1")
            // Its traces would come before the reason on stderr.
            .env_remove("GH_DEBUG")
            .env_remove("DEBUG")
            .env_remove("GH_FORCE_TTY")
            .env_remove("GH_REPO")
            .env_remove("GH_HOST")
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReviewContextPage {
    id: String,
    head_ref_oid: String,
    base_ref_oid: String,
    #[serde(default)]
    viewer_did_author: bool,
    reviews: Connection<PendingReviewPage>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PendingReviewPage {
    id: String,
    author: Option<GitHubActor>,
    comments: TotalCount,
    commit: Option<ReviewCommit>,
}

#[derive(Debug, Deserialize)]
struct ReviewCommit {
    oid: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TotalCount {
    total_count: u64,
}

impl<E: ProcessExecutor> GitHubService<E> {
    /// Runs one mutation and classifies what the forge did with it.
    ///
    /// `payload` is the JSON pointer, under `data`, of the mutation's payload
    /// object. A payload that arrived is proof the mutation applied even if
    /// the response also carries errors for some field of it; a response
    /// with errors and no payload, or a 4xx status other than a timeout, which
    /// GitHub answers before it runs the mutation, is proof it did not;
    /// anything else after the process started is unknown, because the request
    /// may have reached the forge before the failure.
    fn mutate(
        &self,
        repository: &GitHubRepoKey,
        mutation: &str,
        variables: Vec<(&str, GraphQlValue)>,
        payload: &str,
        cancellation: &CancellationToken,
    ) -> Result<ReviewMutationOutcome<serde_json::Value>, GitHubError> {
        self.mutate_within(repository, mutation, variables, payload, None, cancellation)
    }

    /// As [`Self::mutate`], sent before the first of `bounds` or not at all,
    /// and taking at most the second rather than the default.
    fn mutate_within(
        &self,
        repository: &GitHubRepoKey,
        mutation: &str,
        variables: Vec<(&str, GraphQlValue)>,
        payload: &str,
        bounds: Option<(Instant, Duration)>,
        cancellation: &CancellationToken,
    ) -> Result<ReviewMutationOutcome<serde_json::Value>, GitHubError> {
        self.with_transport_scope(&repository.authority(), "graphql", || {
            repository.validate()?;
            if let Some(limit) = polling::rate_limit(&repository.authority()) {
                return Err(GitHubError::RateLimited { limit });
            }
            let mut command = self.graphql_command(repository, mutation, variables);
            if let Some((_, timeout)) = bounds {
                command = command.timeout(timeout);
            }
            let send_by = bounds.map(|(send_by, _)| send_by);
            let output = match self.execute_by(&command, send_by, cancellation) {
                Ok(output) => output,
                Err(failure) if failure.started => {
                    return Ok(ReviewMutationOutcome::OutcomeUnknown { failure });
                }
                Err(failure) => return Ok(ReviewMutationOutcome::NotApplied { failure }),
            };
            if output.exit_code == Some(4) {
                return Err(GitHubError::AuthenticationRequired {
                    host: repository.host.clone(),
                    failure: Box::new(output.require_success(&self.gh).unwrap_err()),
                });
            }
            let body: Option<serde_json::Value> =
                serde_json::from_slice(graphql_body(&output.stdout)).ok();
            let headers =
                &output.stdout[..output.stdout.len() - graphql_body(&output.stdout).len()];
            let limit = classify_failure(&output.stdout, &output.stderr, &polling::resource());
            if let Some(limit) = limit.clone() {
                polling::failed(&repository.authority(), &GitHubError::RateLimited { limit });
            }
            let applied = body
                .as_ref()
                .and_then(|body| body.pointer(&format!("/data{payload}")))
                .filter(|value| !value.is_null())
                .cloned();
            if let Some(value) = applied {
                polling::observed(&repository.authority(), headers);
                if limit.is_none() {
                    polling::succeeded(&repository.authority());
                }
                return Ok(ReviewMutationOutcome::Applied(value));
            }
            let errors: Vec<&serde_json::Value> = body
                .as_ref()
                .and_then(|body| body.get("errors"))
                .and_then(serde_json::Value::as_array)
                .map(|errors| errors.iter().collect())
                .unwrap_or_default();
            if errors.is_empty() {
                let refusal = http_status(headers)
                    .filter(|status| (400..500).contains(status) && *status != 408);
                if let Some(status) = refusal {
                    if let Some(limit) = limit {
                        return Err(GitHubError::RateLimited { limit });
                    }
                    let message = body
                        .as_ref()
                        .and_then(|body| body.get("message"))
                        .and_then(serde_json::Value::as_str)
                        .map_or_else(|| format!("HTTP {status}"), str::to_owned);
                    return Ok(ReviewMutationOutcome::NotApplied {
                        failure: parse_warning(
                            &self.gh,
                            output,
                            format!("GitHub refused: {message}"),
                        ),
                    });
                }
                return Ok(if output.success {
                    ReviewMutationOutcome::OutcomeUnknown {
                        failure: parse_warning(
                            &self.gh,
                            output,
                            "GitHub returned no mutation payload".into(),
                        ),
                    }
                } else {
                    ReviewMutationOutcome::OutcomeUnknown {
                        failure: output.require_success(&self.gh).unwrap_err(),
                    }
                });
            }
            let message = errors
                .iter()
                .filter_map(|error| error.get("message").and_then(serde_json::Value::as_str))
                .collect::<Vec<_>>()
                .join("; ");
            // Only evidence proves the write did not happen: a response with no
            // `data` member never reached execution, and a typed refusal names a
            // check the forge runs before writing. An untyped error beside a null
            // payload is how GitHub reports a timeout or an internal failure, and
            // those can land after the write — retrying them would post twice.
            let refused = body.as_ref().is_some_and(|body| body.get("data").is_none())
                || errors.iter().all(|error| {
                    error
                        .get("type")
                        .and_then(serde_json::Value::as_str)
                        .is_some_and(mutation_refusal_type)
                });
            Ok(if refused {
                ReviewMutationOutcome::NotApplied {
                    failure: parse_warning(&self.gh, output, format!("GitHub refused: {message}")),
                }
            } else {
                ReviewMutationOutcome::OutcomeUnknown {
                    failure: parse_warning(
                        &self.gh,
                        output,
                        format!("GitHub did not confirm the change: {message}"),
                    ),
                }
            })
        })
    }

    /// Decodes an applied payload; a payload the forge sent but this build
    /// cannot read is an unknown outcome, never a failure to apply.
    fn decode_outcome<T: DeserializeOwned>(
        &self,
        outcome: ReviewMutationOutcome<serde_json::Value>,
    ) -> ReviewMutationOutcome<T> {
        match outcome {
            ReviewMutationOutcome::Applied(value) => match decode_value::<T>(&value) {
                Ok(decoded) => ReviewMutationOutcome::Applied(decoded),
                Err(error) => ReviewMutationOutcome::OutcomeUnknown {
                    failure: ProcessFailure {
                        kind: ProcessFailureKind::Exit,
                        program: self.gh.clone(),
                        exit_code: Some(0),
                        signal: None,
                        // Before it is cut, which could hide what marks one.
                        stdout: excerpt(without_credentials(&value.to_string()).as_bytes()),
                        stderr: Vec::new(),
                        message: format!("applied, but the payload was unreadable: {error}"),
                        started: true,
                    },
                },
            },
            ReviewMutationOutcome::NotApplied { failure } => {
                ReviewMutationOutcome::NotApplied { failure }
            }
            ReviewMutationOutcome::OutcomeUnknown { failure } => {
                ReviewMutationOutcome::OutcomeUnknown { failure }
            }
        }
    }
}

impl<E: ProcessExecutor + Send + Sync> GitHubReviewApi for GitHubService<E> {
    fn review_request_page(
        &self,
        repository: &GitHubRepoKey,
        cursor: Option<&str>,
        cancellation: &CancellationToken,
    ) -> Result<review_requests::Page, GitHubError> {
        GitHubService::review_request_page(self, repository, cursor, cancellation)
    }

    fn review_request_history_page(
        &self,
        key: &PullRequestKey,
        before: Option<&str>,
        cancellation: &CancellationToken,
    ) -> Result<review_requests::HistoryPage, GitHubError> {
        GitHubService::review_request_history_page(self, key, before, cancellation)
    }

    fn pull_request(
        &self,
        key: &PullRequestKey,
        cancellation: &CancellationToken,
    ) -> Result<PullRequest, GitHubError> {
        self.view(key, cancellation)
    }
    fn search_pull_requests(
        &self,
        repository: &GitHubRepoKey,
        query: &str,
        cursor: Option<&str>,
        cancellation: &CancellationToken,
    ) -> Result<PullRequestPage, GitHubError> {
        self.search_pull_request_page(repository, query, cursor, cancellation)
    }

    fn pull_request_page(
        &self,
        repository: &GitHubRepoKey,
        cursor: Option<&str>,
        cancellation: &CancellationToken,
    ) -> Result<PullRequestPage, GitHubError> {
        // Creation order is stable while checks and review state change.
        // Updated-order cursors can skip rows as older PRs receive activity.
        let query = format!(
            "query($owner:String!,$name:String!,$cursor:String){{repository(owner:$owner,name:$name){{pullRequests(first:50,after:$cursor,states:OPEN,orderBy:{{field:CREATED_AT,direction:DESC}}){{nodes{{{BROWSER_PULL_REQUEST_FIELDS}}} pageInfo{{hasNextPage endCursor}}}}}}}}"
        );
        let mut variables = vec![
            ("owner", repository.owner.as_str().into()),
            ("name", repository.name.as_str().into()),
        ];
        if let Some(cursor) = cursor {
            variables.push(("cursor", cursor.into()));
        }
        let started_at = polling::now();
        let data = self.graphql(repository, &query, variables, cancellation)?;
        let connection: Connection<serde_json::Value> =
            decode_value(data.pointer("/repository/pullRequests").ok_or_else(|| {
                GitHubError::Inspection("GitHub returned no pull request page.".into())
            })?)?;
        let next = if connection.page_info.has_next_page {
            Some(next_cursor(&connection.page_info, cursor)?)
        } else {
            None
        };
        let mut pull_requests = connection
            .nodes
            .into_iter()
            .map(|value| decode_browser_pull_request(value, repository))
            .collect::<Result<Vec<_>, GitHubError>>()?;
        self.list_failing_checks(
            repository,
            &mut pull_requests,
            BROWSING_CHECKS_WAIT,
            cancellation,
        );
        record_discovered_pull_requests(repository, &pull_requests, started_at, cancellation);
        Ok(PullRequestPage {
            pull_requests,
            next_cursor: next,
        })
    }
    fn review_refresh(
        &self,
        key: &PullRequestKey,
        cancellation: &CancellationToken,
    ) -> Result<ReviewRefresh, GitHubError> {
        self.review_refresh_snapshot(key, cancellation)
    }

    fn review_merge_base(
        &self,
        key: &PullRequestKey,
        base: &str,
        head: &str,
        cancellation: &CancellationToken,
    ) -> Result<String, GitHubError> {
        key.validate_plain()?;
        validate_review_oid(base)?;
        validate_review_oid(head)?;
        let endpoint = format!(
            "repos/{}/{}/compare/{base}...{head}",
            key.repository.owner, key.repository.name
        );
        let command = self.gh_command([
            "api",
            "--include",
            "--hostname",
            &key.repository.authority(),
            &endpoint,
        ]);
        let output = self.run_checked(&command, &key.repository, cancellation)?;
        let data: serde_json::Value = parse_json(graphql_body(&output.stdout))?;
        let oid = data
            .pointer("/merge_base_commit/sha")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| {
                GitHubError::Inspection("GitHub returned no merge base for this anchor".into())
            })?;
        validate_review_oid(oid)?;
        Ok(oid.into())
    }

    fn review_context(
        &self,
        key: &PullRequestKey,
        cancellation: &CancellationToken,
    ) -> Result<ReviewContext, GitHubError> {
        key.validate()?;
        let data = self.graphql(
            &key.repository,
            "query($owner:String!,$name:String!,$number:Int!){viewer{login} repository(owner:$owner,name:$name){pullRequest(number:$number){id headRefOid baseRefOid viewerDidAuthor reviews(first:10,states:[PENDING]){nodes{id author{login} commit{oid} comments{totalCount}} pageInfo{hasNextPage endCursor}}}}}",
            Self::pull_request_variables(key),
            cancellation,
        )?;
        let viewer: GitHubActor = decode_value(
            data.pointer("/viewer")
                .ok_or_else(|| GitHubError::Inspection("GitHub returned no viewer.".into()))?,
        )?;
        let page: ReviewContextPage =
            decode_value(data.pointer("/repository/pullRequest").ok_or_else(|| {
                GitHubError::Inspection("GitHub returned no pull request.".into())
            })?)?;
        // Only the viewer's own pending reviews are visible, but the author
        // check costs nothing and keeps a forge quirk from adopting someone
        // else's draft.
        let pending = page
            .reviews
            .nodes
            .into_iter()
            .find(|review| {
                review
                    .author
                    .as_ref()
                    .is_some_and(|author| author.login == viewer.login)
            })
            .map(|review| PendingReview {
                id: review.id,
                comment_count: review.comments.total_count,
                commit_oid: review.commit.map(|commit| commit.oid),
            });
        Ok(ReviewContext {
            pull_request_id: page.id,
            head_oid: page.head_ref_oid,
            base_oid: page.base_ref_oid,
            viewer: viewer.login,
            viewer_is_author: page.viewer_did_author,
            pending,
        })
    }

    fn pull_request_file_page(
        &self,
        key: &PullRequestKey,
        cursor: Option<&str>,
        cancellation: &CancellationToken,
    ) -> Result<PullRequestFilePage, GitHubError> {
        key.validate()?;
        let mut variables = Self::pull_request_variables(key);
        if let Some(cursor) = cursor {
            variables.push(("cursor", cursor.into()));
        }
        let data = self.graphql(&key.repository,
            "query($owner:String!,$name:String!,$number:Int!,$cursor:String){viewer{login} repository(owner:$owner,name:$name){pullRequest(number:$number){id headRefOid baseRefOid files(first:100,after:$cursor){nodes{path additions deletions changeType viewerViewedState} pageInfo{hasNextPage endCursor}}}}}",
            variables, cancellation)?;
        let pr = data
            .pointer("/repository/pullRequest")
            .ok_or_else(|| GitHubError::Inspection("GitHub returned no pull request.".into()))?;
        let connection: Connection<PullRequestFile> = decode_value(&pr["files"])?;
        let next = if connection.page_info.has_next_page {
            Some(next_cursor(&connection.page_info, cursor)?)
        } else {
            None
        };
        Ok(PullRequestFilePage {
            files: connection.nodes,
            next_cursor: next,
            pull_request_id: decode_value(&pr["id"])?,
            head_oid: decode_value(&pr["headRefOid"])?,
            base_oid: decode_value(&pr["baseRefOid"])?,
            viewer: decode_value(&data["viewer"]["login"])?,
        })
    }

    fn pull_request_files(
        &self,
        key: &PullRequestKey,
        cancellation: &CancellationToken,
    ) -> Result<PullRequestFiles, GitHubError> {
        key.validate()?;
        let mut result = PullRequestFiles::default();
        let mut cursor: Option<String> = None;
        for page in 0..FILE_PAGE_LIMIT {
            let mut variables = Self::pull_request_variables(key);
            if let Some(cursor) = &cursor {
                variables.push(("cursor", cursor.as_str().into()));
            }
            let data = self.graphql(
                &key.repository,
                "query($owner:String!,$name:String!,$number:Int!,$cursor:String){repository(owner:$owner,name:$name){pullRequest(number:$number){files(first:100,after:$cursor){nodes{path additions deletions changeType viewerViewedState} pageInfo{hasNextPage endCursor}}}}}",
                variables,
                cancellation,
            )?;
            let connection: Connection<PullRequestFile> = decode_value(
                data.pointer("/repository/pullRequest/files")
                    .ok_or_else(|| {
                        GitHubError::Inspection("GitHub returned no changed files.".into())
                    })?,
            )?;
            result.files.extend(connection.nodes);
            if !connection.page_info.has_next_page {
                return Ok(result);
            }
            if page + 1 == FILE_PAGE_LIMIT {
                result.truncated = true;
                return Ok(result);
            }
            cursor = Some(next_cursor(&connection.page_info, cursor.as_deref())?);
        }
        Ok(result)
    }

    fn conversation(
        &self,
        key: &PullRequestKey,
        cancellation: &CancellationToken,
    ) -> Result<PullRequestConversation, GitHubError> {
        GitHubService::conversation(self, key, cancellation)
    }

    fn activity(
        &self,
        key: &PullRequestKey,
        cancellation: &CancellationToken,
    ) -> Result<PullRequestActivity, GitHubError> {
        self.pull_request_activity(key, cancellation)
    }

    fn failed_log(
        &self,
        repository: &GitHubRepoKey,
        job: u64,
        cancellation: &CancellationToken,
    ) -> Result<Vec<FailedStep>, GitHubError> {
        self.failed_job_log(repository, job, cancellation)
    }

    fn rerun_failed_jobs(
        &self,
        repository: &GitHubRepoKey,
        run: u64,
        cancellation: &CancellationToken,
    ) -> Result<ReviewMutationOutcome<()>, GitHubError> {
        self.rerun_failed_jobs_of(repository, run, cancellation)
    }

    fn issue_page(
        &self,
        repository: &GitHubRepoKey,
        open: bool,
        search: &str,
        cursor: Option<&str>,
        cancellation: &CancellationToken,
    ) -> Result<IssuePage, GitHubError> {
        self.issues_page(repository, open, search, cursor, cancellation)
    }

    fn issue(
        &self,
        repository: &GitHubRepoKey,
        number: u64,
        cancellation: &CancellationToken,
    ) -> Result<Option<IssueDetail>, GitHubError> {
        self.issue_detail(repository, number, cancellation)
    }

    fn set_issue_state(
        &self,
        repository: &GitHubRepoKey,
        id: &str,
        state: crate::work::IssueState,
        cancellation: &CancellationToken,
    ) -> Result<ReviewMutationOutcome<()>, GitHubError> {
        self.change_issue_state(repository, id, state, cancellation)
    }

    fn start_review(
        &self,
        repository: &GitHubRepoKey,
        pull_request_id: &str,
        commit_oid: &str,
        cancellation: &CancellationToken,
    ) -> Result<ReviewMutationOutcome<PendingReview>, GitHubError> {
        validate_node_id("pull_request_id", pull_request_id)?;
        validate_review_oid(commit_oid)?;
        let outcome = self.mutate(
            repository,
            "mutation($pullRequest:ID!,$commit:GitObjectID!){addPullRequestReview(input:{pullRequestId:$pullRequest,commitOID:$commit}){pullRequestReview{id commit{oid} comments{totalCount}}}}",
            vec![("pullRequest", pull_request_id.into()), ("commit", commit_oid.into())],
            "/addPullRequestReview/pullRequestReview",
            cancellation,
        )?;
        Ok(self
            .decode_outcome::<PendingReviewPage>(outcome)
            .map(|review| PendingReview {
                id: review.id,
                comment_count: review.comments.total_count,
                commit_oid: review.commit.map(|commit| commit.oid),
            }))
    }

    fn add_review_thread(
        &self,
        repository: &GitHubRepoKey,
        request: &AddReviewThreadRequest,
        cancellation: &CancellationToken,
    ) -> Result<ReviewMutationOutcome<PullRequestReviewThread>, GitHubError> {
        request.validate()?;
        let mut variables: Vec<(&str, GraphQlValue)> = vec![
            ("review", request.review_id.as_str().into()),
            ("path", request.path.as_str().into()),
            ("body", request.body.as_str().into()),
        ];
        let query = match request.subject {
            ReviewThreadSubject::Lines {
                line,
                side,
                start_line,
                start_side,
            } => {
                variables.push(("line", line.into()));
                variables.push(("side", side.as_graphql().into()));
                if let Some(start) = start_line {
                    variables.push(("startLine", start.into()));
                    variables.push(("startSide", start_side.unwrap_or(side).as_graphql().into()));
                }
                format!(
                    "mutation($review:ID!,$path:String!,$line:Int!,$side:DiffSide!,$startLine:Int,$startSide:DiffSide,$body:String!){{addPullRequestReviewThread(input:{{pullRequestReviewId:$review,path:$path,line:$line,side:$side,startLine:$startLine,startSide:$startSide,body:$body}}){{thread{{{REVIEW_THREAD_FIELDS}}}}}}}"
                )
            }
            ReviewThreadSubject::File => format!(
                "mutation($review:ID!,$path:String!,$body:String!){{addPullRequestReviewThread(input:{{pullRequestReviewId:$review,path:$path,subjectType:FILE,body:$body}}){{thread{{{REVIEW_THREAD_FIELDS}}}}}}}"
            ),
        };
        let outcome = self.mutate(
            repository,
            &query,
            variables,
            "/addPullRequestReviewThread/thread",
            cancellation,
        )?;
        Ok(self
            .decode_outcome::<ReviewThreadPage>(outcome)
            .map(|mut page| {
                let truncated = page.comments.page_info.has_next_page;
                let comments = std::mem::take(&mut page.comments.nodes);
                page.into_thread(comments, truncated)
            }))
    }

    fn add_single_review_thread(
        &self,
        key: &PullRequestKey,
        commit: &str,
        request: &AddReviewThreadRequest,
        cancellation: &CancellationToken,
    ) -> Result<ReviewMutationOutcome<()>, GitHubError> {
        self.post_single_review_comment(key, commit, request, cancellation)
    }

    fn set_files_viewed(
        &self,
        repository: &GitHubRepoKey,
        pr: &str,
        paths: &[String],
        viewed: bool,
        cancellation: &CancellationToken,
    ) -> Vec<(String, Result<ReviewMutationOutcome<()>, GitHubError>)> {
        self.viewed_batch(repository, pr, paths, viewed, cancellation)
    }

    fn add_comment(
        &self,
        repository: &GitHubRepoKey,
        pull_request_id: &str,
        body: &str,
        cancellation: &CancellationToken,
    ) -> Result<ReviewMutationOutcome<()>, GitHubError> {
        validate_node_id("pull_request_id", pull_request_id)?;
        validate_comment_body(body)?;
        let outcome = self.mutate(
            repository,
            "mutation($pull:ID!,$body:String!){addComment(input:{subjectId:$pull,body:$body}){clientMutationId}}",
            vec![("pull", pull_request_id.into()), ("body", body.into())],
            "/addComment",
            cancellation,
        )?;
        Ok(outcome.map(drop))
    }

    fn reply_to_thread(
        &self,
        repository: &GitHubRepoKey,
        request: &ReplyToThreadRequest,
        cancellation: &CancellationToken,
    ) -> Result<ReviewMutationOutcome<PullRequestComment>, GitHubError> {
        request.validate()?;
        let mut variables: Vec<(&str, GraphQlValue)> = vec![
            ("thread", request.thread_id.as_str().into()),
            ("body", request.body.as_str().into()),
        ];
        if let Some(review) = &request.review_id {
            variables.push(("review", review.as_str().into()));
        }
        let outcome = self.mutate(
            repository,
            &format!(
                "mutation($thread:ID!,$body:String!,$review:ID){{addPullRequestReviewThreadReply(input:{{pullRequestReviewThreadId:$thread,body:$body,pullRequestReviewId:$review}}){{comment{{{REVIEW_COMMENT_FIELDS}}}}}}}"
            ),
            variables,
            "/addPullRequestReviewThreadReply/comment",
            cancellation,
        )?;
        Ok(self.decode_outcome(outcome))
    }

    fn update_comment(
        &self,
        repository: &GitHubRepoKey,
        comment_id: &str,
        body: &str,
        cancellation: &CancellationToken,
    ) -> Result<ReviewMutationOutcome<PullRequestComment>, GitHubError> {
        validate_node_id("comment_id", comment_id)?;
        validate_comment_body(body)?;
        let outcome = self.mutate(
            repository,
            &format!(
                "mutation($comment:ID!,$body:String!){{updatePullRequestReviewComment(input:{{pullRequestReviewCommentId:$comment,body:$body}}){{pullRequestReviewComment{{{REVIEW_COMMENT_FIELDS}}}}}}}"
            ),
            vec![("comment", comment_id.into()), ("body", body.into())],
            "/updatePullRequestReviewComment/pullRequestReviewComment",
            cancellation,
        )?;
        Ok(self.decode_outcome(outcome))
    }

    fn delete_comment(
        &self,
        repository: &GitHubRepoKey,
        comment_id: &str,
        cancellation: &CancellationToken,
    ) -> Result<ReviewMutationOutcome<()>, GitHubError> {
        validate_node_id("comment_id", comment_id)?;
        let outcome = self.mutate(
            repository,
            "mutation($comment:ID!){deletePullRequestReviewComment(input:{id:$comment}){clientMutationId}}",
            vec![("comment", comment_id.into())],
            "/deletePullRequestReviewComment",
            cancellation,
        )?;
        Ok(outcome.map(drop))
    }

    fn submit_review(
        &self,
        repository: &GitHubRepoKey,
        request: &SubmitReviewRequest,
        cancellation: &CancellationToken,
    ) -> Result<ReviewMutationOutcome<SubmittedReview>, GitHubError> {
        request.validate()?;
        let mut variables: Vec<(&str, GraphQlValue)> =
            vec![("event", request.event.as_graphql().into())];
        if !request.body.trim().is_empty() {
            variables.push(("body", request.body.as_str().into()));
        }
        let outcome = match &request.review_id {
            Some(review) => {
                variables.push(("review", review.as_str().into()));
                self.mutate(
                    repository,
                    "mutation($review:ID!,$event:PullRequestReviewEvent!,$body:String){submitPullRequestReview(input:{pullRequestReviewId:$review,event:$event,body:$body}){pullRequestReview{id state url}}}",
                    variables,
                    "/submitPullRequestReview/pullRequestReview",
                    cancellation,
                )?
            }
            None => {
                variables.push(("pullRequest", request.pull_request_id.as_str().into()));
                variables.push(("commit", request.commit_oid.as_str().into()));
                self.mutate(
                    repository,
                    "mutation($pullRequest:ID!,$commit:GitObjectID!,$event:PullRequestReviewEvent!,$body:String){addPullRequestReview(input:{pullRequestId:$pullRequest,commitOID:$commit,event:$event,body:$body}){pullRequestReview{id state url}}}",
                    variables,
                    "/addPullRequestReview/pullRequestReview",
                    cancellation,
                )?
            }
        };
        Ok(self.decode_outcome(outcome))
    }

    fn discard_review(
        &self,
        repository: &GitHubRepoKey,
        review_id: &str,
        cancellation: &CancellationToken,
    ) -> Result<ReviewMutationOutcome<()>, GitHubError> {
        validate_node_id("review_id", review_id)?;
        let outcome = self.mutate(
            repository,
            "mutation($review:ID!){deletePullRequestReview(input:{pullRequestReviewId:$review}){pullRequestReview{id}}}",
            vec![("review", review_id.into())],
            "/deletePullRequestReview",
            cancellation,
        )?;
        Ok(outcome.map(drop))
    }

    fn set_thread_resolved(
        &self,
        repository: &GitHubRepoKey,
        thread_id: &str,
        resolved: bool,
        cancellation: &CancellationToken,
    ) -> Result<ReviewMutationOutcome<()>, GitHubError> {
        validate_node_id("thread_id", thread_id)?;
        let (mutation, payload) = if resolved {
            (
                "mutation($thread:ID!){resolveReviewThread(input:{threadId:$thread}){thread{id isResolved}}}",
                "/resolveReviewThread/thread",
            )
        } else {
            (
                "mutation($thread:ID!){unresolveReviewThread(input:{threadId:$thread}){thread{id isResolved}}}",
                "/unresolveReviewThread/thread",
            )
        };
        let outcome = self.mutate(
            repository,
            mutation,
            vec![("thread", thread_id.into())],
            payload,
            cancellation,
        )?;
        Ok(outcome.map(drop))
    }

    fn set_file_viewed(
        &self,
        repository: &GitHubRepoKey,
        pull_request_id: &str,
        path: &str,
        viewed: bool,
        cancellation: &CancellationToken,
    ) -> Result<ReviewMutationOutcome<()>, GitHubError> {
        validate_node_id("pull_request_id", pull_request_id)?;
        validate_review_path(path)?;
        let (mutation, payload) = if viewed {
            (
                "mutation($pullRequest:ID!,$path:String!){markFileAsViewed(input:{pullRequestId:$pullRequest,path:$path}){clientMutationId}}",
                "/markFileAsViewed",
            )
        } else {
            (
                "mutation($pullRequest:ID!,$path:String!){unmarkFileAsViewed(input:{pullRequestId:$pullRequest,path:$path}){clientMutationId}}",
                "/unmarkFileAsViewed",
            )
        };
        let outcome = self.mutate(
            repository,
            mutation,
            vec![
                ("pullRequest", pull_request_id.into()),
                ("path", path.into()),
            ],
            payload,
            cancellation,
        )?;
        Ok(outcome.map(drop))
    }

    fn list_pull_requests(
        &self,
        request: &ListPullRequestsRequest,
        cancellation: &CancellationToken,
    ) -> Result<Vec<PullRequest>, GitHubError> {
        self.list(request, cancellation)
    }
}

/// Only authentication probes classify unsupported JSON flags. An arbitrary
/// API failure must retain its original authentication or connectivity error.
fn require_auth_status_json(output: &ProcessOutput, gh: &Path) -> Result<(), GitHubError> {
    if !output.success
        && String::from_utf8_lossy(&output.stderr)
            .lines()
            .any(|line| line.trim() == "unknown flag: --json")
    {
        return Err(GitHubError::UnsupportedAuthStatus {
            failure: Box::new(output.clone().require_success(gh).unwrap_err()),
        });
    }
    Ok(())
}

pub fn parse_auth_status(output: &[u8], host: &str) -> Result<GhAuthStatus, GitHubError> {
    let envelope: GhAuthEnvelope = parse_json(output)?;
    let accounts = envelope
        .hosts
        .iter()
        .find(|(candidate, _)| candidate.eq_ignore_ascii_case(host))
        .map(|(_, accounts)| accounts)
        .ok_or_else(|| GitHubError::NoActiveAccount(host.into()))?;
    let account = accounts
        .iter()
        .find(|account| account.active)
        .ok_or_else(|| GitHubError::NoActiveAccount(host.into()))?;
    // Offline, gh reports the account as one it couldn't check. That says
    // nothing about whether it is signed in.
    let unreached = match (account.state.as_str(), account.error.as_deref()) {
        ("timeout", _) => Some("the check of its account timed out"),
        ("error", Some(error)) if is_connection_failure(error) => Some(error),
        _ => None,
    };
    if let Some(why) = unreached {
        return Err(GitHubError::Inspection(format!(
            "error connecting to {host}: {why}"
        )));
    }
    let state = match account.state.as_str() {
        "success" => GhAuthState::Authenticated,
        "none" | "unauthenticated" => GhAuthState::Unauthenticated,
        // gh says "error" of a token GitHub rejected and of a GitHub it
        // couldn't reach or that returned a server error alike.
        "error" | "failed" => match &account.error {
            Some(error) if !error.trim().is_empty() && !is_token_rejection(error) => {
                GhAuthState::Unchecked(error.clone())
            }
            _ => GhAuthState::Invalid,
        },
        value => GhAuthState::Unknown(value.into()),
    };
    Ok(GhAuthStatus {
        host: account.host.clone(),
        login: account.login.clone(),
        state,
        scopes: account.scopes.clone(),
        git_protocol: account.git_protocol.clone(),
    })
}

pub fn parse_pull_request_list(
    output: &[u8],
    repository: &GitHubRepoKey,
) -> Result<Vec<PullRequest>, GitHubError> {
    let pull_requests: Vec<PullRequest> = parse_json(output)?;
    for pull_request in &pull_requests {
        validate_pull_request(pull_request, repository)?;
    }
    Ok(pull_requests)
}

pub fn parse_pull_request(
    output: &[u8],
    repository: &GitHubRepoKey,
) -> Result<PullRequest, GitHubError> {
    let pull_request: PullRequest = parse_json(output)?;
    validate_pull_request(&pull_request, repository)?;
    Ok(pull_request)
}

/// GraphQL selection for one browser row. Every source of browser rows (open
/// pages, repository search, exact number) selects the same fields so a row's
/// check summary and filter membership do not depend on how it was found.
///
/// A pull request's hover card in a chat reads its mergeability and size from
/// here. GitHub prices a query by the connections it pages through, so these
/// scalars cost the shared account nothing; the checks' own names and counts
/// would be another connection on every row, and stay with the reads that
/// need them.
pub(crate) const BROWSER_PULL_REQUEST_FIELDS: &str = "id number title state isDraft headRefName headRefOid baseRefName baseRefOid author{login} updatedAt url reviewDecision mergeable additions deletions changedFiles headRepository{name owner{login}} commits(last:1){nodes{commit{statusCheckRollup{state}}}}";

/// Decode a row selected with [`BROWSER_PULL_REQUEST_FIELDS`].
pub(crate) fn decode_browser_pull_request(
    mut value: serde_json::Value,
    repository: &GitHubRepoKey,
) -> Result<PullRequest, GitHubError> {
    // The aggregate state is enough for the browser filter; the detailed
    // review header loads individual checks on demand.
    if let Some(state) = value
        .pointer("/commits/nodes/0/commit/statusCheckRollup/state")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
    {
        value["statusCheckRollup"] = serde_json::json!([{
            "__typename": "StatusContext",
            "context": "All checks",
            "state": state,
            "targetUrl": null
        }]);
    }
    if let Some(owner) = value.pointer("/headRepository/owner").cloned() {
        value["headRepositoryOwner"] = owner;
    }
    let pull_request: PullRequest = decode_value(&value)?;
    validate_pull_request(&pull_request, repository)?;
    Ok(pull_request)
}

/// Shares `pull_requests`, asked for at `asked_at` in Unix seconds, with other
/// readers. A change GitHub saw since may not be in them.
fn record_discovered_pull_requests<'a>(
    repository: &GitHubRepoKey,
    pull_requests: impl IntoIterator<Item = &'a PullRequest>,
    asked_at: u64,
    cancellation: &CancellationToken,
) {
    let items: Vec<&PullRequest> = pull_requests.into_iter().collect();
    if items.is_empty() {
        return;
    }
    branch_heads::record_discovered_pull_requests(
        repository,
        items.iter().copied(),
        asked_at,
        cancellation,
    );
    numbered::record_discovered_pull_requests(repository, items, asked_at, cancellation);
}

fn validate_pull_request(
    pull_request: &PullRequest,
    repository: &GitHubRepoKey,
) -> Result<(), GitHubError> {
    if pull_request.number == 0
        || pull_request_number(&pull_request.url, repository)? != pull_request.number
    {
        return Err(
            GitHubValidationError::InvalidPullRequestUrl(pull_request.url.to_string()).into(),
        );
    }
    Ok(())
}

fn parse_created_url(output: &[u8], repository: &GitHubRepoKey) -> Result<Url, GitHubError> {
    let text = std::str::from_utf8(output).map_err(|error| GitHubError::InvalidJson {
        message: format!("gh create output was not UTF-8: {error}"),
        excerpt: excerpt(output),
    })?;
    let candidate = text
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .ok_or_else(|| GitHubValidationError::InvalidPullRequestUrl("empty output".into()))?;
    let url = Url::parse(candidate.trim())
        .map_err(|_| GitHubValidationError::InvalidPullRequestUrl(candidate.into()))?;
    pull_request_number(&url, repository)?;
    Ok(url)
}

pub fn pull_request_number(
    url: &Url,
    repository: &GitHubRepoKey,
) -> Result<u64, GitHubValidationError> {
    let expected_port = repository.port.or_else(|| match url.scheme() {
        "https" => Some(443),
        _ => None,
    });
    let actual_port = url.port_or_known_default();
    if url.scheme() != "https"
        || url.username() != ""
        || url.password().is_some()
        || !url
            .host_str()
            .is_some_and(|host| host.eq_ignore_ascii_case(&repository.host))
        || actual_port != expected_port
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(GitHubValidationError::InvalidPullRequestUrl(
            url.to_string(),
        ));
    }
    let segments: Vec<_> = url
        .path_segments()
        .ok_or_else(|| GitHubValidationError::InvalidPullRequestUrl(url.to_string()))?
        .collect();
    if segments.len() != 4
        || !segments[0].eq_ignore_ascii_case(&repository.owner)
        || !segments[1].eq_ignore_ascii_case(&repository.name)
        || segments[2] != "pull"
    {
        return Err(GitHubValidationError::InvalidPullRequestUrl(
            url.to_string(),
        ));
    }
    segments[3]
        .parse::<u64>()
        .ok()
        .filter(|number| *number > 0)
        .ok_or_else(|| GitHubValidationError::InvalidPullRequestUrl(url.to_string()))
}

fn decode_value<T: DeserializeOwned>(value: &serde_json::Value) -> Result<T, GitHubError> {
    T::deserialize(value).map_err(|error| {
        GitHubError::Inspection(format!("Invalid GitHub conversation response: {error}"))
    })
}

/// `gh api --include` exposes reset headers even on a successful final request.
fn graphql_body(mut bytes: &[u8]) -> &[u8] {
    while bytes.starts_with(b"HTTP/") {
        let boundary = bytes
            .windows(4)
            .position(|part| part == b"\r\n\r\n")
            .map(|i| i + 4)
            .or_else(|| {
                bytes
                    .windows(2)
                    .position(|part| part == b"\n\n")
                    .map(|i| i + 2)
            });
        let Some(boundary) = boundary else {
            return bytes;
        };
        bytes = &bytes[boundary..];
    }
    bytes
}

/// The status of the last response in what precedes [`graphql_body`].
fn http_status(headers: &[u8]) -> Option<u16> {
    String::from_utf8_lossy(headers)
        .lines()
        .rev()
        .find_map(|line| line.strip_prefix("HTTP/"))?
        .split_whitespace()
        .nth(1)?
        .parse()
        .ok()
}

/// Every gh call shares the host budget, so any completed request is evidence
/// the host recovered, not only the surface that backed off.
fn charge_host<T>(
    repository: &GitHubRepoKey,
    result: Result<T, GitHubError>,
) -> Result<T, GitHubError> {
    match &result {
        Ok(_) => polling::succeeded(&repository.authority()),
        Err(error) => polling::failed(&repository.authority(), error),
    }
    result
}

/// How [`GitHubService::graphql_allowing_not_found`] reads.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct GraphQlRead {
    /// A `repository` GitHub cannot resolve, because it doesn't exist or
    /// isn't visible, is an answer, `null` in the data, not a failure.
    pub repository_may_be_missing: bool,
    /// How long the request may take, rather than the default.
    pub timeout: Option<Duration>,
}

/// The data of a GraphQL envelope whose errors all say a nested object is
/// missing: each is `NOT_FOUND` at a path whose parent object was found. A
/// missing top-level object, such as a deleted or inaccessible repository,
/// stays a failure unless `repository_may_be_missing` and it is the
/// `repository`.
fn not_found_data(output: &[u8], repository_may_be_missing: bool) -> Option<serde_json::Value> {
    let mut envelope: serde_json::Value = serde_json::from_slice(output).ok()?;
    let data = envelope.as_object_mut()?.remove("data")?;
    let errors = envelope.get("errors")?.as_array()?;
    let missing_repository = |path: &[serde_json::Value]| {
        repository_may_be_missing
            && matches!(path, [serde_json::Value::String(root)] if root == "repository")
            && data
                .get("repository")
                .is_some_and(serde_json::Value::is_null)
    };
    let found_parent = |path: &[serde_json::Value]| {
        path.split_last().is_some_and(|(_, parent)| {
            !parent.is_empty()
                && parent
                    .iter()
                    .try_fold(&data, |value, segment| match segment {
                        serde_json::Value::String(key) => value.get(key.as_str()),
                        serde_json::Value::Number(index) => {
                            value.get(usize::try_from(index.as_u64()?).ok()?)
                        }
                        _ => None,
                    })
                    .is_some_and(serde_json::Value::is_object)
        })
    };
    let not_found = |error: &serde_json::Value| {
        error.get("type").and_then(serde_json::Value::as_str) == Some("NOT_FOUND")
            && error
                .get("path")
                .and_then(serde_json::Value::as_array)
                .is_some_and(|path| found_parent(path) || missing_repository(path))
    };
    (data.is_object() && !errors.is_empty() && errors.iter().all(not_found)).then_some(data)
}

/// The data and the errors of a GraphQL envelope that has both.
fn partial_data(output: &[u8]) -> Option<(serde_json::Value, Vec<serde_json::Value>)> {
    let mut envelope: serde_json::Value = serde_json::from_slice(output).ok()?;
    let envelope = envelope.as_object_mut()?;
    let data = envelope.remove("data").filter(|data| data.is_object())?;
    match envelope.remove("errors")? {
        serde_json::Value::Array(errors) if !errors.is_empty() => Some((data, errors)),
        _ => None,
    }
}

fn parse_graphql(output: &[u8]) -> Result<serde_json::Value, GitHubError> {
    let mut envelope: serde_json::Value = parse_json(graphql_body(output))?;
    if envelope
        .get("errors")
        .and_then(serde_json::Value::as_array)
        .is_some_and(|errors| !errors.is_empty())
        && let Some(limit) = polling::classify(
            &format!(
                "{}\n{}",
                String::from_utf8_lossy(&output[..output.len() - graphql_body(output).len()]),
                envelope
                    .get("errors")
                    .map(ToString::to_string)
                    .unwrap_or_default()
            ),
            polling::now(),
        )
    {
        return Err(GitHubError::RateLimited { limit });
    }
    if let Some(errors) = envelope.get("errors").and_then(serde_json::Value::as_array)
        && !errors.is_empty()
    {
        let messages = errors
            .iter()
            .filter_map(|error| error.get("message").and_then(serde_json::Value::as_str))
            .collect::<Vec<_>>()
            .join("; ");
        return Err(GitHubError::Inspection(format!(
            "GitHub GraphQL error: {messages}"
        )));
    }
    envelope
        .as_object_mut()
        .and_then(|envelope| envelope.remove("data"))
        .filter(|data| data.is_object())
        .ok_or_else(|| GitHubError::Inspection("GitHub returned no GraphQL data.".into()))
}

fn next_cursor(info: &PageInfo, previous: Option<&str>) -> Result<String, GitHubError> {
    info.end_cursor
        .as_ref()
        .filter(|cursor| !cursor.is_empty() && Some(cursor.as_str()) != previous)
        .cloned()
        .ok_or_else(|| GitHubError::Inspection("GitHub pagination did not advance.".into()))
}

fn parse_json<T: DeserializeOwned>(output: &[u8]) -> Result<T, GitHubError> {
    serde_json::from_slice(output).map_err(|error| GitHubError::InvalidJson {
        message: error.to_string(),
        excerpt: excerpt(output),
    })
}

fn attach_process<T>(
    result: Result<T, GitHubError>,
    process: &ProcessOutput,
) -> Result<T, GitHubError> {
    result.map_err(|source| GitHubError::InvalidResponse {
        source: Box::new(source),
        process: process.clone(),
    })
}

fn excerpt(output: &[u8]) -> Vec<u8> {
    output[..output.len().min(1024)].to_vec()
}

/// GraphQL error types GitHub raises before a mutation writes anything, so a
/// response carrying only these proves the change was not applied.
fn mutation_refusal_type(kind: &str) -> bool {
    matches!(
        kind,
        "NOT_FOUND" | "FORBIDDEN" | "UNPROCESSABLE" | "INSUFFICIENT_SCOPES" | "RATE_LIMITED"
    )
}

fn parse_warning(program: &Path, output: ProcessOutput, message: String) -> ProcessFailure {
    ProcessFailure {
        kind: ProcessFailureKind::Io,
        program: program.to_path_buf(),
        exit_code: output.exit_code,
        signal: output.signal,
        stdout: output.stdout,
        stderr: output.stderr,
        message,
        started: true,
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod fixture_forge_tests;
#[cfg(test)]
mod pull_request_identity_tests;
