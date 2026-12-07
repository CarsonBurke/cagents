//! Answers a window's Git request on the worktree's device.

#[cfg(test)]
mod tests;

use super::{
    CancellationToken, RepositoryReply, RepositoryRequest, RepositoryService, UNREADABLE_REQUEST,
    run,
};
use cagents::device_service::{MAX_DEVICE_IMAGE_BYTES, Reply, mutation_lock};
use cagents::fs_safety;
use cagents::process::{CommandSpec, ProcessFailure, ProcessOutput, SystemProcessExecutor};
use cagents::repository::{MentionFilesRead, MentionFilesUnavailable};
use std::{os::fd::BorrowedFd, path::PathBuf};

pub fn execute(request: String, output_peer: Option<BorrowedFd<'_>>) -> Result<Reply, String> {
    serde_json::from_str(&request)
        .map_err(|error| format!("{UNREADABLE_REQUEST}: {error}"))
        .and_then(|request| repository(request, MAX_DEVICE_IMAGE_BYTES, output_peer))
        .map(Reply::Repository)
}

/// The largest diff side a device sends. Two of them, escaped as JSON, stay
/// well inside one IPC frame; a larger side is reported as too large to show,
/// as one past the service's own limit is.
const MAX_REMOTE_DIFF_SIDE_BYTES: u64 = 2 * 1024 * 1024;

fn select_repository_worktree(request: &mut RepositoryRequest) -> Result<PathBuf, String> {
    let requested = request.worktree();
    let worktree = std::fs::canonicalize(requested).map_err(|error| {
        if matches!(
            error.kind(),
            std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
        ) {
            format!(
                "The device checkout could not be found at {}. Open an existing checkout to see its changes.",
                requested.display()
            )
        } else {
            format!("Couldn't read the device checkout at {}: {error}", requested.display())
        }
    })?;
    request.use_selected_worktree(&worktree);
    Ok(worktree)
}

/// Answers a device window's source-control request, as JSON text.
fn repository(
    mut request: RepositoryRequest,
    reply_limit: usize,
    output_peer: Option<BorrowedFd<'_>>,
) -> Result<String, String> {
    // A mention's listing names why it can't be had as a value, so the
    // window can tell a missing folder or an outsized listing from a failure.
    let mention = matches!(request, RepositoryRequest::MentionFiles { .. });
    let unavailable = |reason| {
        serde_json::to_string(&RepositoryReply::MentionFiles(
            MentionFilesRead::Unavailable(reason),
        ))
        .map_err(|error| error.to_string())
    };
    let worktree = match select_repository_worktree(&mut request) {
        Err(_) if mention => return unavailable(MentionFilesUnavailable::CheckoutMissing),
        selected => selected?,
    };
    // A change waits for any other change to the same worktree, from this
    // window or another, as Device files' Git operations do.
    let too_large = match &request {
        RepositoryRequest::Snapshot { files: true, .. } => {
            "This checkout has too many files to list from the device. Use Changes, or choose Browse files on the device in the project's menu."
        }
        RepositoryRequest::Snapshot { .. } => {
            "There are too many changes to send from the device. Collapse Untracked, or run git status in a terminal on the device."
        }
        RepositoryRequest::Diff(_) => {
            "This comparison is too large to send from the device. Open the file on the device instead."
        }
        RepositoryRequest::FileInventory { .. } => {
            "This checkout has too many files to list from the device. Browse its folders instead."
        }
        _ => {
            "The device's answer is too large to send. Run git in a terminal on the device instead."
        }
    };
    let selected = request
        .mutates()
        .then(|| fs_safety::Root::open(&worktree))
        .transpose()
        .map_err(|error| error.to_string())?;
    // A pane's save also waits for Device files' save of the same file,
    // which holds only the file. The worktree is always taken first.
    let file = match &request {
        RepositoryRequest::WriteFile(write) => Some(mutation_lock(worktree.join(&write.path))),
        _ => None,
    };
    let lock = selected.as_ref().map(|_| mutation_lock(worktree));
    let _guard = lock
        .as_ref()
        .map(|lock| lock.lock().unwrap_or_else(|poison| poison.into_inner()));
    let _file_guard = file
        .as_ref()
        .map(|lock| lock.lock().unwrap_or_else(|poison| poison.into_inner()));
    if let Some(selected) = &selected {
        cagents::repository::check_checkout_location(selected)
            .map_err(|error| error.to_string())?;
    }
    let cancellation = CancellationToken::new();
    let reply = if let Some(peer) = output_peer.filter(|_| mention) {
        let service = RepositoryService::new("git", std::sync::Arc::new(MentionExecutor(peer)));
        run(request, &service, selected.as_ref(), &cancellation)
    } else if let Some(executor) = DeadlineExecutor::for_request(&request) {
        let service = RepositoryService::new("git", std::sync::Arc::new(executor));
        run(request, &service, selected.as_ref(), &cancellation)
    } else {
        run(
            request,
            &RepositoryService::system("git"),
            selected.as_ref(),
            &cancellation,
        )
    }
    .map_err(|error| error.to_string())?
    .bounded(MAX_REMOTE_DIFF_SIDE_BYTES);
    let encoded = serde_json::to_string(&reply).map_err(|error| error.to_string())?;
    if encoded.len() > reply_limit {
        if mention {
            return unavailable(MentionFilesUnavailable::TooLarge);
        }
        return Err(too_large.into());
    }
    Ok(encoded)
}

/// Once its reply is unreachable, a mention listing has no other effects to finish.
struct MentionExecutor<'a>(BorrowedFd<'a>);

impl cagents::process::ProcessExecutor for MentionExecutor<'_> {
    fn execute(
        &self,
        command: &CommandSpec,
        cancellation: &CancellationToken,
    ) -> Result<ProcessOutput, ProcessFailure> {
        SystemProcessExecutor.execute_with_output_peer(command, cancellation, Some(self.0))
    }
}

/// Bounds a request that waits on the network: a push, which holds the
/// device's mutation lock across it and every reconciliation command, even
/// those that deliberately use a fresh cancellation token, and gh's GitHub
/// reads and pull request creation, which would otherwise outlive the
/// window's wait and pile up behind each other on the device.
struct DeadlineExecutor {
    deadline: std::time::Instant,
    /// The longest any one command may run.
    per_command: std::time::Duration,
}

impl DeadlineExecutor {
    /// The limits for `request`, when it waits on the network. Each fits
    /// within the window's two-minute wait for the device's answer.
    fn for_request(request: &RepositoryRequest) -> Option<Self> {
        use std::time::Duration;
        // A command is capped below the whole budget to leave room for a
        // follow-up check after one times out.
        let (budget, per_command) = match request {
            RepositoryRequest::Push(_) => (Duration::from_secs(45), Duration::from_secs(30)),
            RepositoryRequest::GitHub { .. } | RepositoryRequest::CreatePullRequest { .. } => {
                (Duration::from_secs(90), Duration::from_secs(60))
            }
            _ => return None,
        };
        Some(Self {
            deadline: std::time::Instant::now() + budget,
            per_command,
        })
    }
}

impl cagents::process::ProcessExecutor for DeadlineExecutor {
    fn execute(
        &self,
        command: &cagents::process::CommandSpec,
        cancellation: &cagents::process::CancellationToken,
    ) -> Result<cagents::process::ProcessOutput, cagents::process::ProcessFailure> {
        use cagents::process::{ProcessFailureKind, SystemProcessExecutor, process_failure};
        let remaining = self
            .deadline
            .saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            return Err(process_failure(
                command,
                ProcessFailureKind::TimedOut,
                "the device ran out of time for this request",
                false,
            ));
        }
        let limit = remaining.min(self.per_command);
        let command = command
            .clone()
            .timeout(command.timeout.map_or(limit, |timeout| timeout.min(limit)));
        SystemProcessExecutor.execute(&command, cancellation)
    }
}
