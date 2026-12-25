//! Runs source-control requests against the checkout that owns them.
#![cfg(any(feature = "host", feature = "ui"))]

#[cfg(feature = "ui")]
mod commit_all;
#[cfg(feature = "host")]
pub mod device;
#[cfg(feature = "ui")]
mod device_review;
mod discard_recovery;
mod files;
mod history_mutations;
mod index;
mod replaced_folders;
mod stash;
pub mod upstream;

#[cfg(all(test, target_os = "linux"))]
use cagents::{process, test_fixture};
#[cfg(all(test, target_os = "linux"))]
#[path = "../../../tests/support/isolated_git.rs"]
mod isolated_git;
#[cfg(all(test, target_os = "linux"))]
#[path = "../../../tests/support/repository_scale.rs"]
mod scale_support;

#[cfg(feature = "ui")]
pub use commit_all::{CommitAll, commit_all};
#[cfg(feature = "ui")]
pub use device_review::{
    DeviceReview, device_polling_scope, review_outdated, window_picture, window_review,
};
pub use history_mutations::HistoryMutations;
pub use index::Index;

#[cfg(feature = "ui")]
use cagents::device_service::{Steps, repository_change};
use cagents::github::{
    BranchHead, BranchPullRequest, GitHubAvailability, GitHubRepoKey, GitHubService, PullRequest,
};
use cagents::repository::{
    CancellationToken, GitHubRead, ProcessExecutor, RepositoryError, RepositoryReply,
    RepositoryRequest, RepositoryService, SnapshotRead, StatusSnapshot, ValidationError,
    WorkingFiles,
};
use cagents::work::PullRequestState;

/// How many saved discards one answer lists, each with all its paths.
const OFFERED_DISCARDS: usize = 8;

const _: Option<&str> = option_env!("CAGENTS_CHECKOUT_ROOT");

pub use cagents::repository::{UNREADABLE_REQUEST, predates_request};

/// Answers the request against the worktree it names. A device mutation carries
/// the checkout it selected before acquiring the device lock.
fn run<E: ProcessExecutor>(
    request: RepositoryRequest,
    service: &RepositoryService<E>,
    checkout: Option<&cagents::fs_safety::Root>,
    cancellation: &CancellationToken,
) -> Result<RepositoryReply, RepositoryError> {
    let index = Index::new(service);
    let history = HistoryMutations::new(service);
    Ok(match request {
        RepositoryRequest::Snapshot {
            worktree,
            options,
            previous,
            files,
            ignored,
        } => {
            if files && ignored {
                let (read, ignored) = service.browsing_snapshot_if_changed(
                    &worktree,
                    options,
                    previous.as_ref(),
                    cancellation,
                )?;
                return Ok(RepositoryReply::BrowsingSnapshot { read, ignored });
            }
            let mut read =
                service.snapshot_if_changed(&worktree, options, previous.as_ref(), cancellation)?;
            if !files && let SnapshotRead::Changed { snapshot, .. } = &mut read {
                snapshot.files = WorkingFiles {
                    tracked_count: snapshot.files.tracked_count,
                    ..WorkingFiles::default()
                };
            }
            RepositoryReply::Snapshot(read)
        }
        RepositoryRequest::MentionFiles { worktree, previous } => RepositoryReply::MentionFiles(
            service.mention_files(&worktree, previous, cancellation)?,
        ),
        RepositoryRequest::History(request) => {
            RepositoryReply::History(service.history(&request, cancellation)?)
        }
        RepositoryRequest::CommitFiles {
            worktree,
            oid,
            parent,
        } => RepositoryReply::Files(service.commit_diff_entries(
            &worktree,
            &oid,
            parent.as_ref(),
            cancellation,
        )?),
        RepositoryRequest::BranchComparison { worktree, base_ref } => {
            RepositoryReply::BranchComparison(service.branch_comparison(
                &worktree,
                &base_ref,
                cancellation,
            )?)
        }
        RepositoryRequest::Diff(request) => {
            RepositoryReply::Diff(service.diff(&request, cancellation)?)
        }
        RepositoryRequest::Stage(request) => {
            RepositoryReply::Mutation(index.stage(&request, cancellation)?)
        }
        RepositoryRequest::StageWithConflictMarkers(request) => {
            RepositoryReply::Mutation(index.stage_with_conflict_markers(&request, cancellation)?)
        }
        RepositoryRequest::Unstage(request) => {
            RepositoryReply::Mutation(index.unstage(&request, cancellation)?)
        }
        RepositoryRequest::ApplyIndexPatch(request) => {
            RepositoryReply::Mutation(index.apply_index_patch(&request, cancellation)?)
        }
        RepositoryRequest::Discard(request) => {
            RepositoryReply::Mutation(index.discard_in(&request, checkout, cancellation)?.outcome)
        }
        RepositoryRequest::DiscardUndoably(request) => {
            RepositoryReply::Discarded(index.discard_in(&request, checkout, cancellation)?)
        }
        RepositoryRequest::RestoreDiscarded { worktree, recovery } => RepositoryReply::Discarded(
            index.restore_discarded(&worktree, checkout, &recovery, cancellation)?,
        ),
        RepositoryRequest::SavedDiscards { worktree } => {
            let mut saved = index
                .saved_discards(&worktree)
                .map_err(|error| ValidationError::Io(error.to_string()))?;
            saved.truncate(OFFERED_DISCARDS);
            RepositoryReply::SavedDiscards(saved)
        }
        RepositoryRequest::Commit {
            request,
            amend,
            amends,
            shown,
        } => RepositoryReply::Commit(history.commit_shown(
            &request,
            amend,
            amends.as_ref(),
            shown.as_ref(),
            cancellation,
        )?),
        RepositoryRequest::CommitMessage { worktree, oid } => {
            RepositoryReply::CommitMessage(history.message(&worktree, &oid, cancellation)?)
        }
        RepositoryRequest::Push(request) => {
            RepositoryReply::Push(service.push(&request, cancellation)?)
        }
        RepositoryRequest::PushCommit { request, commit } => {
            RepositoryReply::Push(service.push_commit(&request, &commit, cancellation)?)
        }
        RepositoryRequest::Abort { worktree, kind } => {
            RepositoryReply::Mutation(history.abort_operation(&worktree, kind, cancellation)?)
        }
        RepositoryRequest::Continue {
            worktree,
            kind,
            message,
            shown,
        } => RepositoryReply::Mutation(history.continue_operation(
            &worktree,
            kind,
            shown.as_ref(),
            message.as_deref(),
            cancellation,
        )?),
        RepositoryRequest::Skip { worktree, kind } => {
            RepositoryReply::Mutation(history.skip_operation(&worktree, kind, cancellation)?)
        }
        RepositoryRequest::Fetch { worktree, remote } => {
            RepositoryReply::Mutation(upstream::fetch(service, &worktree, &remote, cancellation)?)
        }
        RepositoryRequest::Pull {
            worktree,
            remote,
            branch,
            how,
        } => RepositoryReply::Mutation(upstream::pull(
            service,
            &worktree,
            &remote,
            &branch,
            how,
            cancellation,
        )?),
        RepositoryRequest::Stashes { worktree } => {
            RepositoryReply::Stashes(stash::Stashes::new(service, &worktree).list(cancellation)?)
        }
        RepositoryRequest::Stash { worktree, message } => RepositoryReply::Mutation(
            stash::Stashes::new(service, &worktree).push(&message, cancellation)?,
        ),
        RepositoryRequest::RestoreStash { worktree, stash } => RepositoryReply::Mutation(
            stash::Stashes::new(service, &worktree).restore(&stash, cancellation)?,
        ),
        RepositoryRequest::DropStash { worktree, stash } => RepositoryReply::Mutation(
            stash::Stashes::new(service, &worktree).drop(&stash, cancellation)?,
        ),
        RepositoryRequest::GitHub {
            worktree,
            revalidate,
            branches,
        } => RepositoryReply::GitHub(read_github(
            service,
            &service.github("gh"),
            &worktree,
            revalidate,
            &branches,
            cancellation,
        )),
        RepositoryRequest::Statuses { checkouts, .. } => {
            RepositoryReply::Statuses(read_statuses(service, &checkouts, cancellation))
        }
        RepositoryRequest::FileInventory { worktree, previous } => RepositoryReply::FileInventory(
            service.file_inventory(&worktree, previous, cancellation)?,
        ),
        RepositoryRequest::ReadFile(request) => RepositoryReply::File(files::read(&request)?),
        RepositoryRequest::WriteFile(request) => RepositoryReply::FileWritten(files::write(
            &request,
            checkout,
            cagents::fs_safety::sync_directory,
        )?),
        RepositoryRequest::CreatePullRequest { request, .. } => {
            RepositoryReply::PullRequestCreated(
                service
                    .github("gh")
                    .create(&request, cancellation)
                    .map_err(|error| error.to_string()),
            )
        }
        // The daemon builds each of its commands; the window sends values.
        RepositoryRequest::Review {
            worktree,
            operation,
        } => RepositoryReply::Review(operation.answer(service, &worktree, cancellation)),
        RepositoryRequest::WorkRange {
            worktree,
            base,
            head,
        } => {
            RepositoryReply::WorkRange(service.work_range(&worktree, &base, &head, cancellation)?)
        }
        RepositoryRequest::PushRemote { worktree, branch } => {
            RepositoryReply::PushRemote(service.push_remote(&worktree, &branch, cancellation)?)
        }
        RepositoryRequest::PushPreview { request, commit } => {
            RepositoryReply::PushPreview(service.push_preview(&request, &commit, cancellation)?)
        }
    })
}

/// How many checkouts [`read_statuses`] reads at once.
const STATUS_READERS: usize = 4;

/// [`RepositoryRequest::Statuses`]. A checkout that can't be read is left
/// out, so it doesn't keep the others from being shown.
fn read_statuses<E: ProcessExecutor>(
    service: &RepositoryService<E>,
    checkouts: &[std::path::PathBuf],
    cancellation: &CancellationToken,
) -> Vec<(std::path::PathBuf, StatusSnapshot)> {
    let next = std::sync::atomic::AtomicUsize::new(0);
    let read = || {
        let mut statuses = Vec::new();
        while let Some(checkout) =
            checkouts.get(next.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
        {
            if let Ok(mut status) = service.status_with_untracked(checkout, false, cancellation) {
                status.entries = Vec::new();
                statuses.push((checkout.clone(), status));
            }
        }
        statuses
    };
    std::thread::scope(|scope| {
        let readers = (0..STATUS_READERS.min(checkouts.len()))
            .map(|_| scope.spawn(read))
            .collect::<Vec<_>>();
        readers
            .into_iter()
            .flat_map(|reader| reader.join().unwrap_or_default())
            .collect()
    })
}

/// [`RepositoryRequest::GitHub`]: the repository `worktree`'s remotes name,
/// as a project load reads it, and where each checkout's branch pushes.
fn read_github<E: ProcessExecutor, G: ProcessExecutor>(
    service: &RepositoryService<E>,
    github: &GitHubService<G>,
    worktree: &std::path::Path,
    revalidate: bool,
    branches: &[(std::path::PathBuf, String)],
    cancellation: &CancellationToken,
) -> GitHubRead {
    let mut availability = match service.remotes(worktree, cancellation) {
        Ok(remotes) => {
            github
                .read_repository(worktree, &remotes, revalidate, cancellation)
                .availability
        }
        Err(error) => GitHubAvailability::Failed {
            detail: error.to_string(),
        },
    };
    let sources = branches
        .iter()
        .filter_map(|(checkout, branch)| {
            let key = cagents::github::worktree_head_repository(checkout, branch, cancellation)?;
            Some((checkout, branch, key))
        })
        .collect::<Vec<_>>();
    if let GitHubAvailability::Ready {
        repository_key,
        pull_requests,
        ..
    } = &mut availability
    {
        let unlisted = unlisted_pull_requests(
            service,
            github,
            worktree,
            repository_key,
            pull_requests.iter().map(|(pull_request, _)| pull_request),
            sources
                .iter()
                .map(|(_, branch, source)| (branch.as_str(), source)),
            cancellation,
        );
        pull_requests.extend(unlisted.into_iter().map(|pull_request| {
            let checks = pull_request.check_summaries();
            (pull_request, checks)
        }));
    }
    let head_repositories = sources
        .into_iter()
        .map(|(checkout, _, source)| (checkout.clone(), source))
        .collect();
    GitHubRead {
        availability,
        head_repositories,
    }
}

/// The pull request last found for a branch: the repository asked, the one the
/// branch pushes to and its name.
type FoundPullRequests =
    std::collections::HashMap<(GitHubRepoKey, GitHubRepoKey, String), PullRequest>;

/// What GitHub last found for branches its listings left out. A read it
/// doesn't answer shows these, as a pull request doesn't end because GitHub
/// is out of reach.
static LAST_FOUND: std::sync::LazyLock<std::sync::Mutex<FoundPullRequests>> =
    std::sync::LazyLock::new(Default::default);

/// How many of those are kept. A computer with more branches forgets them all,
/// and learns them again with the next answer.
const LAST_FOUND_LIMIT: usize = 1024;

/// How long GitHub has to answer for the branches a listing left out. The
/// listing is already read, and waits no longer than this for them.
const UNLISTED_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

/// The pull requests of checked-out branches that `listed`, a page of the
/// repository's latest, doesn't show: each branch's open one, or one that
/// ended at exactly the branch's commit. One that ended elsewhere says nothing
/// of the commits since. A branch GitHub doesn't answer for keeps what it last
/// said of it.
fn unlisted_pull_requests<'a, E: ProcessExecutor, G: ProcessExecutor>(
    service: &RepositoryService<E>,
    github: &GitHubService<G>,
    worktree: &std::path::Path,
    repository: &GitHubRepoKey,
    listed: impl Iterator<Item = &'a PullRequest> + Clone,
    branches: impl Iterator<Item = (&'a str, &'a GitHubRepoKey)>,
    cancellation: &CancellationToken,
) -> Vec<PullRequest> {
    let mut branches = branches.peekable();
    if branches.peek().is_none() {
        return Vec::new();
    }
    let Ok(refs) = service.ref_listing(worktree, cancellation) else {
        return Vec::new();
    };
    let tips = refs
        .local
        .iter()
        .map(|branch| (branch.name.short_name(), branch.oid.as_str()))
        .collect::<std::collections::HashMap<_, _>>();
    let describes = |pull_request: &PullRequest, head: &BranchHead| {
        pull_request.head_ref_name == head.branch
            && pull_request.belongs_to_head(&head.head_repository)
            && (pull_request.work_state() == PullRequestState::Open
                || pull_request.head_ref_oid == head.head_oid)
    };
    let mut heads = Vec::<BranchHead>::new();
    for (branch, source) in branches {
        // A branch without a commit yet has no pull request.
        let Some(tip) = tips.get(branch) else {
            continue;
        };
        let head = BranchHead {
            head_repository: source.clone(),
            branch: branch.to_owned(),
            head_oid: (*tip).to_owned(),
        };
        if !heads.contains(&head) && !listed.clone().any(|listed| describes(listed, &head)) {
            heads.push(head);
        }
    }
    let (answers, _) =
        github.read_branch_heads(repository, &heads, Some(UNLISTED_TIMEOUT), cancellation);
    let mut unlisted = Vec::<PullRequest>::new();
    let mut last_found = LAST_FOUND
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    for (head, answer) in heads.iter().zip(answers) {
        let key = (
            repository.clone(),
            head.head_repository.clone(),
            head.branch.clone(),
        );
        let found = match answer {
            BranchPullRequest::Found(found) => {
                if last_found.len() >= LAST_FOUND_LIMIT && !last_found.contains_key(&key) {
                    last_found.clear();
                }
                last_found.insert(key, (*found).clone());
                Some(*found)
            }
            BranchPullRequest::Missing => {
                last_found.remove(&key);
                None
            }
            BranchPullRequest::Unanswered => last_found.get(&key).cloned(),
        };
        if let Some(found) = found
            && describes(&found, head)
            && !listed.clone().any(|known| known.number == found.number)
            && !unlisted.iter().any(|known| known.number == found.number)
        {
            unlisted.push(found);
        }
    }
    unlisted
}

/// Learns where the tools are that hooks and filters may run for `request`.
/// Saving a file runs none, and doesn't wait.
#[cfg(feature = "ui")]
fn find_tools(request: &RepositoryRequest) {
    if request.mutates() && !matches!(request, RepositoryRequest::WriteFile(_)) {
        cagents::account::probe::ask_shell();
    }
}

/// As [`answer_repository`] for a repository on this computer, but with the
/// usual time limit on Git's hooks, for a caller that can't cancel them.
#[cfg(feature = "ui")]
pub fn answer_within_limit(
    request: RepositoryRequest,
    cancellation: &CancellationToken,
) -> Result<RepositoryReply, String> {
    find_tools(&request);
    run(
        request,
        &RepositoryService::system("git"),
        None,
        cancellation,
    )
    .map_err(|error| error.to_string())
}

/// Answers a source-control request where the window's worktrees are: on
/// this computer with its own Git, or in a device window by the device's.
/// `cancellation` stops a local answer, and one a device is asked for that is
/// [`RepositoryRequest::stoppable`]; anything else there runs to its end.
#[cfg(feature = "ui")]
pub fn answer_repository(
    request: RepositoryRequest,
    cancellation: &CancellationToken,
) -> Result<RepositoryReply, String> {
    if !cagents::device::is_remote() {
        return answer_here(request, cancellation);
    }
    if request.fetches_for_review() {
        let encoded = serde_json::to_string(&request).map_err(|error| error.to_string())?;
        return match repository_change::fetch_for_review(encoded, cancellation) {
            // One that stops other changes, but not this one yet.
            Err(repository_change::Failure::Failed(message)) if predates_request(&message) => {
                ask_device(request, cagents::device_service::request_for_reader)
            }
            answer => fetched_for_review(answer),
        };
    }
    if request.stoppable() || changes_whole(&request) {
        return change_on_device(&request, cancellation, &mut Steps::default());
    }
    ask_device(request, cagents::device_service::request_for_reader)
}

/// As [`answer_repository`], but tells a device's connection being lost from
/// what the device answered.
#[cfg(feature = "ui")]
pub fn answer_repository_read(
    request: RepositoryRequest,
    cancellation: &CancellationToken,
) -> Result<RepositoryReply, cagents::device_service::ReadFailure> {
    if !cagents::device::is_remote() {
        return answer_here(request, cancellation).map_err(Into::into);
    }
    ask_device(request, cagents::device_service::request_read)
}

/// As [`answer_repository`], for requests made one right after another: a
/// device is asked over the connection `steps` holds, so that only the first
/// waits for connecting.
#[cfg(feature = "ui")]
pub fn answer_step(
    steps: &mut Steps,
    request: RepositoryRequest,
    cancellation: &CancellationToken,
) -> Result<RepositoryReply, String> {
    if !cagents::device::is_remote() {
        return answer_here(request, cancellation);
    }
    if request.stoppable() || changes_whole(&request) {
        return change_on_device(&request, cancellation, steps);
    }
    ask_device(request, |operation| steps.request_for_reader(operation))
}

#[cfg(feature = "ui")]
fn answer_here(
    request: RepositoryRequest,
    cancellation: &CancellationToken,
) -> Result<RepositoryReply, String> {
    find_tools(&request);
    run(
        request,
        &RepositoryService::system("git").waits_for_hooks(),
        None,
        cancellation,
    )
    .map_err(|error| error.to_string())
}

/// Has the device make a change that is [`RepositoryRequest::stoppable`] or
/// that it [makes whole](changes_whole).
#[cfg(feature = "ui")]
fn change_on_device(
    request: &RepositoryRequest,
    cancellation: &CancellationToken,
    steps: &mut Steps,
) -> Result<RepositoryReply, String> {
    change_device(request, |encoded| {
        if request.stoppable() {
            repository_change::change(encoded, cancellation, steps)
        } else {
            repository_change::change_whole(encoded, steps)
        }
    })
}

/// Whether a device makes this change of its checkout to the end, whatever
/// its window does, and says what became of it.
#[cfg(feature = "ui")]
fn changes_whole(request: &RepositoryRequest) -> bool {
    matches!(
        request,
        RepositoryRequest::StageWithConflictMarkers(_)
            | RepositoryRequest::Unstage(_)
            | RepositoryRequest::ApplyIndexPatch(_)
            | RepositoryRequest::Discard(_)
            | RepositoryRequest::DiscardUndoably(_)
            | RepositoryRequest::RestoreDiscarded { .. }
            | RepositoryRequest::Abort { .. }
            | RepositoryRequest::DropStash { .. }
    )
}

/// Has the device make a change by asking `send`. An error says that it wasn't
/// made: one whose answer never came, or can't be read, is an outcome nobody
/// knows.
#[cfg(feature = "ui")]
fn change_device(
    request: &RepositoryRequest,
    send: impl FnOnce(String) -> Result<String, repository_change::Failure>,
) -> Result<RepositoryReply, String> {
    let encoded = serde_json::to_string(request).map_err(|error| error.to_string())?;
    device_changed(request, send(encoded))
}

/// What the device's `answer` to a review's fetch says. A lost one is a plain
/// failure: the fetch changes nothing the person has, and is asked for again.
#[cfg(feature = "ui")]
fn fetched_for_review(
    answer: Result<String, repository_change::Failure>,
) -> Result<RepositoryReply, String> {
    use repository_change::Failure;

    match answer {
        Ok(reply) => serde_json::from_str(&reply)
            .map_err(|error| format!("The device's answer could not be read: {error}")),
        Err(Failure::Failed(message) | Failure::Unknown(message)) => Err(message),
    }
}

/// What the device's `answer` to `request` says became of it.
#[cfg(feature = "ui")]
fn device_changed(
    request: &RepositoryRequest,
    answer: Result<String, repository_change::Failure>,
) -> Result<RepositoryReply, String> {
    use repository_change::Failure;

    match answer {
        Ok(reply) => Ok(serde_json::from_str(&reply).unwrap_or_else(|error| {
            outcome_unknown(
                request,
                format!("The device's answer could not be read: {error}"),
            )
        })),
        Err(Failure::Unknown(reason)) => Ok(outcome_unknown(request, reason)),
        Err(Failure::Failed(message)) => Err(message),
    }
}

/// The reply to a changing `request` whose own was lost for `reason`.
#[cfg(feature = "ui")]
fn outcome_unknown(request: &RepositoryRequest, reason: String) -> RepositoryReply {
    use cagents::repository::{
        CommitOutcome, Discarded, MutationFailure, MutationOutcome, PushOutcome,
    };

    let failure = MutationFailure::Rejected { reason };
    match request {
        RepositoryRequest::Commit { .. } => {
            RepositoryReply::Commit(CommitOutcome::OutcomeUnknown { failure })
        }
        RepositoryRequest::Push(_) | RepositoryRequest::PushCommit { .. } => {
            RepositoryReply::Push(PushOutcome::OutcomeUnknown { failure })
        }
        RepositoryRequest::DiscardUndoably(_) | RepositoryRequest::RestoreDiscarded { .. } => {
            RepositoryReply::Discarded(Discarded::nothing_saved(MutationOutcome::OutcomeUnknown {
                failure,
            }))
        }
        _ => RepositoryReply::Mutation(MutationOutcome::OutcomeUnknown { failure }),
    }
}

#[cfg(feature = "ui")]
pub enum DeviceMentionFailure {
    TimedOut,
    Failed(String),
}

#[cfg(feature = "ui")]
impl From<String> for DeviceMentionFailure {
    fn from(message: String) -> Self {
        Self::Failed(message)
    }
}

/// Reads the file suggestions on the selected device before the transport
/// deadline, including the connection's handshake and authentication.
#[cfg(feature = "ui")]
pub fn read_device_mention_files(
    worktree: std::path::PathBuf,
    previous: Option<cagents::repository::MentionFilesDigest>,
    deadline: std::time::Instant,
) -> Result<cagents::repository::MentionFilesRead, DeviceMentionFailure> {
    use cagents::control::ControlError;

    ask_device(
        RepositoryRequest::MentionFiles { worktree, previous },
        |operation| {
            cagents::device_service::request_read_until(operation, deadline).map_err(|error| {
                match error {
                    ControlError::DeviceReadTimeout => DeviceMentionFailure::TimedOut,
                    error => DeviceMentionFailure::Failed(error.reason()),
                }
            })
        },
    )?
    .into_mention_files()
    .map_err(DeviceMentionFailure::from)
}

#[cfg(feature = "ui")]
fn ask_device<E: From<String>>(
    request: RepositoryRequest,
    send: impl FnOnce(cagents::device_service::Operation) -> Result<cagents::device_service::Reply, E>,
) -> Result<RepositoryReply, E> {
    use cagents::device_service::{Operation, Reply};

    let request = serde_json::to_string(&request).map_err(|error| error.to_string())?;
    match send(Operation::Repository(request))? {
        Reply::Repository(encoded) => serde_json::from_str(&encoded)
            .map_err(|error| format!("The device's answer could not be read: {error}").into()),
        _ => Err("Unexpected device response".to_owned().into()),
    }
}

cagents::test_binary_setup!();

#[cfg(all(test, feature = "ui"))]
mod device_answer_tests;
