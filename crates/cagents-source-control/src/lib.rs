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
pub use device_review::{DeviceReview, device_polling_scope, review_outdated, window_review};
pub use history_mutations::HistoryMutations;
pub use index::Index;

use cagents::github::{GitHubAvailability, GitHubService};
use cagents::repository::{
    CancellationToken, GitHubRead, ProcessExecutor, RepositoryError, RepositoryReply,
    RepositoryRequest, RepositoryService, SnapshotRead, StatusSnapshot, ValidationError,
    WorkingFiles,
};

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
        RepositoryRequest::KeptDiscards { worktree } => {
            let mut kept = index
                .kept_discards(&worktree)
                .map_err(|error| ValidationError::Io(error.to_string()))?;
            kept.undoable.truncate(OFFERED_DISCARDS);
            kept.stranded.truncate(OFFERED_DISCARDS);
            RepositoryReply::KeptDiscards(kept)
        }
        RepositoryRequest::DismissDiscard { worktree, recovery } => {
            index
                .dismiss_discard(&worktree, checkout, &recovery)
                .map_err(|error| ValidationError::Io(error.to_string()))?;
            RepositoryReply::DiscardDismissed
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
    let availability = match service.remotes(worktree, cancellation) {
        Ok(remotes) => {
            github
                .read_repository(worktree, &remotes, revalidate, cancellation)
                .availability
        }
        Err(error) => GitHubAvailability::Failed {
            detail: error.to_string(),
        },
    };
    let head_repositories = branches
        .iter()
        .filter_map(|(checkout, branch)| {
            let key = cagents::github::worktree_head_repository(checkout, branch, cancellation)?;
            Some((checkout.clone(), key))
        })
        .collect();
    GitHubRead {
        availability,
        head_repositories,
    }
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
/// `cancellation` stops a local answer; a device's runs to its end.
#[cfg(feature = "ui")]
pub fn answer_repository(
    request: RepositoryRequest,
    cancellation: &CancellationToken,
) -> Result<RepositoryReply, String> {
    if !cagents::device::is_remote() {
        find_tools(&request);
        return run(
            request,
            &RepositoryService::system("git").waits_for_hooks(),
            None,
            cancellation,
        )
        .map_err(|error| error.to_string());
    }
    ask_device(request, cagents::device_service::request_for_reader)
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
