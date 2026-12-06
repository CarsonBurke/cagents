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

use cagents::github::{GitHubAvailability, GitHubService};
use cagents::repository::{
    CancellationToken, GitHubRead, ProcessExecutor, RepositoryError, RepositoryReply,
    RepositoryRequest, RepositoryService, SnapshotRead, WorkingFiles,
};

const _: Option<&str> = option_env!("CAGENTS_CHECKOUT_ROOT");

/// How a device's daemon begins its refusal of a request it can't read,
/// which is how one from before a request was added answers it.
pub const UNREADABLE_REQUEST: &str = "The device could not read this request";

/// Whether `error`, a device's refusal, says it predates the request.
pub fn predates_request(error: &str) -> bool {
    error.starts_with(UNREADABLE_REQUEST)
}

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
        RepositoryRequest::CreatePullRequest { request, .. } => {
            RepositoryReply::PullRequestCreated(
                service
                    .github("gh")
                    .create(&request, cancellation)
                    .map_err(|error| error.to_string()),
            )
        }
        // A refusal is the command's failure to start, so the window's
        // service reports it as it would a gh or Git that isn't there.
        RepositoryRequest::Command { worktree, command } => {
            RepositoryReply::Command(match command.authorize(&worktree) {
                Ok(spec) => service.executor().execute(&spec, cancellation),
                Err(refusal) => Err(cagents::process::process_failure(
                    &cagents::process::CommandSpec::new(command.program.executable()),
                    cagents::process::ProcessFailureKind::Spawn,
                    &refusal,
                    false,
                )),
            })
        }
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

/// gh and Git for a window's review of a pull request in `worktree`: this
/// computer's, or in a device window the device's, through
/// [`DeviceProcessExecutor`].
#[cfg(feature = "ui")]
pub fn window_executor(worktree: &std::path::Path) -> cagents::process::SharedProcessExecutor {
    if cagents::device::is_remote() {
        std::sync::Arc::new(DeviceProcessExecutor::new(worktree.to_path_buf()))
    } else {
        std::sync::Arc::new(cagents::process::SystemProcessExecutor)
    }
}

/// Runs a window's gh and Git commands on its device, in one checkout, as
/// [`RepositoryRequest::Command`]s the device's daemon allows or refuses.
/// A command it is waiting on runs to its end on the device; cancelling
/// stops only one not yet sent.
#[cfg(feature = "ui")]
#[derive(Debug, Clone)]
pub struct DeviceProcessExecutor {
    worktree: std::path::PathBuf,
}

#[cfg(feature = "ui")]
impl DeviceProcessExecutor {
    pub fn new(worktree: std::path::PathBuf) -> Self {
        Self { worktree }
    }

    /// The request that asks the device to run `spec`.
    pub fn request(
        &self,
        spec: &cagents::process::CommandSpec,
    ) -> Result<RepositoryRequest, String> {
        Ok(RepositoryRequest::Command {
            worktree: self.worktree.clone(),
            command: cagents::repository::DeviceCommand::from_spec(spec)?,
        })
    }
}

/// What a window says when its device's daemon predates running a review's
/// commands, for a device named `device`.
#[cfg(feature = "ui")]
pub fn review_outdated(device: Option<&str>) -> String {
    match device {
        Some(device) => {
            format!("{device} has an older cagents. Update {device} to review pull requests here.")
        }
        None => "This device has an older cagents. Update it to review pull requests here.".into(),
    }
}

/// The device's answer to a command, or the failure that stands for it. A
/// device that couldn't read the request is too old to run it, so it never
/// started; any other unanswered request may have run, as a mutation's
/// outcome is then unknown.
#[cfg(feature = "ui")]
fn device_command_outcome(
    spec: &cagents::process::CommandSpec,
    answer: Result<RepositoryReply, String>,
    device: Option<&str>,
) -> Result<cagents::process::ProcessOutput, cagents::process::ProcessFailure> {
    use cagents::process::{ProcessFailureKind, process_failure};
    match answer.and_then(RepositoryReply::into_command) {
        Ok(result) => result,
        Err(error) if predates_request(&error) => Err(process_failure(
            spec,
            ProcessFailureKind::Spawn,
            &review_outdated(device),
            false,
        )),
        Err(error) => Err(process_failure(spec, ProcessFailureKind::Io, &error, true)),
    }
}

#[cfg(feature = "ui")]
impl ProcessExecutor for DeviceProcessExecutor {
    fn execute(
        &self,
        spec: &cagents::process::CommandSpec,
        cancellation: &CancellationToken,
    ) -> Result<cagents::process::ProcessOutput, cagents::process::ProcessFailure> {
        use cagents::process::{ProcessFailureKind, process_failure};
        if cancellation.is_cancelled() {
            return Err(process_failure(
                spec,
                ProcessFailureKind::Cancelled,
                "operation was cancelled before launch",
                false,
            ));
        }
        let request = self
            .request(spec)
            .map_err(|refusal| process_failure(spec, ProcessFailureKind::Spawn, &refusal, false))?;
        device_command_outcome(
            spec,
            answer_repository(request, cancellation),
            cagents::device::selected().map(|device| device.name.as_str()),
        )
    }
}

/// A device too old to run a review's commands says to update it, and
/// neither is mistaken for one whose command failed.
#[cfg(all(test, feature = "ui"))]
#[test]
fn an_older_device_says_to_update_it_to_review() {
    use cagents::process::{CommandSpec, ProcessFailureKind};

    let spec = CommandSpec::new("gh").args(["api", "graphql"]);
    let outdated = device_command_outcome(
        &spec,
        Err(format!("{UNREADABLE_REQUEST}: unknown variant `Command`")),
        Some("studio"),
    )
    .unwrap_err();
    assert_eq!(outdated.kind, ProcessFailureKind::Spawn);
    assert!(!outdated.started);
    assert_eq!(
        outdated.message,
        "studio has an older cagents. Update studio to review pull requests here."
    );
    let lost = device_command_outcome(&spec, Err("The device stopped answering".into()), None)
        .unwrap_err();
    assert_eq!(lost.kind, ProcessFailureKind::Io);
    assert!(lost.started, "a lost answer may have run");
    let refused = DeviceProcessExecutor::new("/srv/demo".into())
        .request(&CommandSpec::new("sh").arg("-c"))
        .unwrap_err();
    assert!(refused.contains("only gh and Git"), "{refused}");
}

cagents::test_binary_setup!();
