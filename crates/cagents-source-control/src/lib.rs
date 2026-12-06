//! Runs source-control requests against the checkout that owns them.
#![cfg(any(feature = "host", feature = "ui"))]

#[cfg(feature = "host")]
pub mod device;
mod history_mutations;
mod index;

#[cfg(all(test, target_os = "linux"))]
use cagents::process;
#[cfg(all(test, target_os = "linux"))]
#[path = "../../../tests/support/isolated_git.rs"]
mod isolated_git;
#[cfg(all(test, target_os = "linux"))]
#[path = "../../../tests/support/repository_scale.rs"]
mod scale_support;

pub use history_mutations::HistoryMutations;
pub use index::Index;

use cagents::repository::{
    CancellationToken, ProcessExecutor, RepositoryError, RepositoryReply, RepositoryRequest,
    RepositoryService, SnapshotRead, WorkingFiles,
};

const _: Option<&str> = option_env!("CAGENTS_CHECKOUT_ROOT");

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
        } => {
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
            RepositoryReply::Mutation(index.discard_in(&request, checkout, cancellation)?)
        }
        RepositoryRequest::Commit { request, amend } => {
            RepositoryReply::Commit(history.commit_with_amend(&request, amend, cancellation)?)
        }
        RepositoryRequest::Push(request) => {
            RepositoryReply::Push(service.push(&request, cancellation)?)
        }
        RepositoryRequest::Abort { worktree, kind } => {
            RepositoryReply::Mutation(history.abort_operation(&worktree, kind, cancellation)?)
        }
        RepositoryRequest::Continue {
            worktree,
            kind,
            message,
        } => RepositoryReply::Mutation(history.continue_operation(
            &worktree,
            kind,
            message.as_deref(),
            cancellation,
        )?),
        RepositoryRequest::Skip { worktree, kind } => {
            RepositoryReply::Mutation(history.skip_operation(&worktree, kind, cancellation)?)
        }
    })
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
        return run(
            request,
            &RepositoryService::system("git"),
            None,
            cancellation,
        )
        .map_err(|error| error.to_string());
    }
    use cagents::device_service::{Operation, Reply, request_for_reader};

    let request = serde_json::to_string(&request).map_err(|error| error.to_string())?;
    match request_for_reader(Operation::Repository(request))? {
        Reply::Repository(encoded) => serde_json::from_str(&encoded)
            .map_err(|error| format!("The device's answer could not be read: {error}")),
        _ => Err("Unexpected device response".into()),
    }
}

cagents::test_binary_setup!();
