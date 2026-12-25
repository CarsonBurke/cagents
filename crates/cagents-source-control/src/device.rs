//! Answers a window's Git request on the worktree's device.

#[cfg(test)]
mod tests;

use super::{
    CancellationToken, RepositoryReply, RepositoryRequest, RepositoryService, UNREADABLE_REQUEST,
    run,
};
use cagents::device_service::{MAX_DEVICE_IMAGE_BYTES, Reply, STARTED_TOO_LATE, mutation_lock};
use cagents::fs_safety;
use cagents::process::{
    CommandSpec, ProcessFailure, ProcessOutput, SystemProcessExecutor, clock::BootInstant,
};
use cagents::repository::{
    MentionFilesRead, MentionFilesUnavailable, PullHow, REVIEW_FETCH_LIMIT, ReviewFailure,
    editor_file::SaveExpectation,
};
use std::{
    os::fd::BorrowedFd,
    path::PathBuf,
    sync::{Mutex, MutexGuard, PoisonError, TryLockError},
};

pub fn execute(request: String) -> Result<Reply, String> {
    execute_for_peer(request, None, BootInstant::now())
}

/// Answers a request of a window that has waited since `asked` at the
/// earliest. A change that the window may have given up on isn't started.
pub fn execute_for_peer(
    request: String,
    output_peer: Option<BorrowedFd<'_>>,
    asked: BootInstant,
) -> Result<Reply, String> {
    let request =
        serde_json::from_str(&request).map_err(|error| format!("{UNREADABLE_REQUEST}: {error}"))?;
    repository(request, MAX_DEVICE_IMAGE_BYTES, output_peer, asked, None).map(Reply::Repository)
}

pub fn execute_request_for_peer(
    request: RepositoryRequest,
    output_peer: Option<BorrowedFd<'_>>,
) -> Result<Reply, String> {
    repository(
        request,
        MAX_DEVICE_IMAGE_BYTES,
        output_peer,
        BootInstant::now(),
        None,
    )
    .map(Reply::Repository)
}

/// Makes a change that `cancellation` stops, also while it waits for another
/// change to the same worktree, and returns the reply as JSON. Refuses one
/// that stopping could leave half done. Its window has waited for it since
/// `asked` at the earliest, so its time limits count from then.
pub fn change(
    request: &str,
    asked: BootInstant,
    cancellation: &CancellationToken,
) -> Result<String, String> {
    let request: RepositoryRequest =
        serde_json::from_str(request).map_err(|error| format!("{UNREADABLE_REQUEST}: {error}"))?;
    if !request.stoppable() {
        return Err(format!(
            "{UNREADABLE_REQUEST}: this change can't be cancelled"
        ));
    }
    repository(
        request,
        MAX_DEVICE_IMAGE_BYTES,
        None,
        asked,
        Some(cancellation),
    )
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

/// Answers a device window's source-control request, as JSON text. The window
/// asked for it at `asked` or later.
fn repository(
    mut request: RepositoryRequest,
    reply_limit: usize,
    output_peer: Option<BorrowedFd<'_>>,
    asked: BootInstant,
    cancellation: Option<&CancellationToken>,
) -> Result<String, String> {
    if matches!(&request, RepositoryRequest::WriteFile(write)
        if !matches!(write.expected, SaveExpectation::Observed { .. }))
    {
        return Err(
            "Update the window's cagents installation before saving files on this device.".into(),
        );
    }
    // A mention's listing names why it can't be had as a value, so the
    // window can tell a missing folder or an outsized listing from a failure.
    let mention = matches!(request, RepositoryRequest::MentionFiles { .. });
    let unavailable = |reason| {
        serde_json::to_string(&RepositoryReply::MentionFiles(
            MentionFilesRead::Unavailable(reason),
        ))
        .map_err(|error| error.to_string())
    };
    let review = matches!(request, RepositoryRequest::Review { .. });
    let preflight_failed = |message| {
        if review {
            serde_json::to_string(&RepositoryReply::Review(Err(ReviewFailure::Refused(
                message,
            ))))
            .map_err(|error| error.to_string())
        } else {
            Err(message)
        }
    };
    let worktree = match select_repository_worktree(&mut request) {
        Err(_) if mention => return unavailable(MentionFilesUnavailable::CheckoutMissing),
        Err(error) => return preflight_failed(error),
        Ok(selected) => selected,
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
        RepositoryRequest::Review { .. } => {
            "This part of the review is too large to send from the device. Open the pull request on GitHub instead."
        }
        _ => {
            "The device's answer is too large to send. Run git in a terminal on the device instead."
        }
    };
    let selected = match request
        .mutates()
        .then(|| fs_safety::Root::open(&worktree))
        .transpose()
    {
        Ok(selected) => selected,
        Err(error) => return preflight_failed(error.to_string()),
    };
    // A pane's save waits only for another save of the same file, as Device
    // files' does, and not for a commit's hooks or a push: it compares what
    // the file holds before it replaces it.
    let lock = match &request {
        RepositoryRequest::WriteFile(write) => Some(mutation_lock(worktree.join(&write.path))),
        // A review's fetch may take minutes. It changes only the review's own
        // refs, for which reviews take turns by themselves.
        RepositoryRequest::Review { .. } => None,
        _ => selected.as_ref().map(|_| mutation_lock(worktree)),
    };
    // The window's wait began before this one's, so a change's limits do too.
    // A read does no harm late, and may come on a connection idle for long.
    let limits = if cancellation.is_some() {
        DeadlineExecutor::for_change(&request, asked)
    } else if request.mutates() {
        DeadlineExecutor::for_request(&request, asked)
    } else {
        DeadlineExecutor::for_request(&request, BootInstant::now())
    };
    let _guard = match (&lock, cancellation) {
        (Some(lock), Some(cancellation)) => match lock_unless(lock, cancellation) {
            Some(guard) => Some(guard),
            None => return preflight_failed("It was cancelled before it began.".into()),
        },
        (Some(lock), None) => Some(lock.lock().unwrap_or_else(PoisonError::into_inner)),
        (None, _) => None,
    };
    if selected.is_some()
        && limits
            .as_ref()
            .is_some_and(DeadlineExecutor::waited_too_long)
    {
        return preflight_failed(STARTED_TOO_LATE.into());
    }
    if let Some(selected) = &selected
        && let Err(error) = cagents::repository::check_checkout_location(selected)
    {
        return preflight_failed(error.to_string());
    }
    let cancellation = cancellation.cloned().unwrap_or_default();
    let reply = if let Some(peer) = output_peer.filter(|_| mention) {
        let service = RepositoryService::new("git", std::sync::Arc::new(MentionExecutor(peer)));
        run(request, &service, selected.as_ref(), &cancellation)
    } else if let Some(executor) = limits {
        let service =
            RepositoryService::new("git", std::sync::Arc::new(executor)).with_shell_tools();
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

/// Waits for `lock` unless `cancellation` comes first. A mutex can't be waited
/// for along with anything else, so this looks at both in turn.
fn lock_unless<'lock>(
    lock: &'lock Mutex<()>,
    cancellation: &CancellationToken,
) -> Option<MutexGuard<'lock, ()>> {
    const LOOK_AGAIN: std::time::Duration = std::time::Duration::from_millis(50);
    loop {
        if cancellation.is_cancelled() {
            return None;
        }
        match lock.try_lock() {
            Ok(guard) => return Some(guard),
            Err(TryLockError::Poisoned(poison)) => return Some(poison.into_inner()),
            Err(TryLockError::WouldBlock) => std::thread::sleep(LOOK_AGAIN),
        }
    }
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

/// Bounds a change of the checkout, and what else waits on the network.
///
/// A window that hears nothing for two minutes says so and lets the person
/// go on. A change it asked for must not be made after that: a discard would
/// take whatever was written since. So a change that couldn't start in time
/// is refused, and one that did is over, every reconciliation command
/// included, while its window still waits to hear what a hook said. gh's
/// GitHub reads and pull request creation would otherwise pile up behind each
/// other on the device.
struct DeadlineExecutor {
    deadline: BootInstant,
    /// A change that starts later than this would likely be cut off half way.
    latest_start: BootInstant,
    /// The longest any one command may run.
    per_command: std::time::Duration,
    /// A review's: its output is capped to fit in the answer, and its Git
    /// and gh are [`confined`].
    review: bool,
}

/// The most a review's command may print on the device, so what the review
/// makes of it fits in one IPC frame.
const MAX_REVIEW_STDOUT_BYTES: usize = 4 * 1024 * 1024;

/// The environment that would lead gh or Git away from the checkout and
/// repository the daemon chose, or have them say more than they should.
const REVIEW_REMOVED_ENVIRONMENT: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_COMMON_DIR",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_CONFIG",
    "GIT_CONFIG_GLOBAL",
    "GIT_CONFIG_SYSTEM",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
    "GH_HOST",
    "GH_REPO",
    "GH_DEBUG",
    "GH_FORCE_TTY",
];

/// `command`, a review's, confined to what the daemon chose: Git without
/// hooks, a file system monitor other than the person's own or a bare
/// repository it happens upon, neither program paging or prompting, and
/// neither pointed elsewhere by the daemon's own environment. The system's Git
/// configuration stays: it is the administrator's, and holds the credential
/// helpers, proxies and certificates a fetch may need.
pub(crate) fn confined(command: &cagents::process::CommandSpec) -> cagents::process::CommandSpec {
    let mut command = command.clone();
    if command.program == std::path::Path::new("git") {
        let mut arguments: Vec<std::ffi::OsString> = [
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "safe.bareRepository=explicit",
        ]
        .into_iter()
        .map(Into::into)
        .collect();
        arguments.append(&mut command.arguments);
        command.arguments = arguments;
        command = command
            .env("GIT_PAGER", "cat")
            .env("GIT_TERMINAL_PROMPT", "0");
    } else {
        command = command
            .env("GH_PAGER", "cat")
            .env("GH_PROMPT_DISABLED", "1");
    }
    for name in REVIEW_REMOVED_ENVIRONMENT {
        command = command.env_remove(name);
    }
    command
}

/// What a pull keeps back to undo joining the branches when that is cut off.
const UNDO_JOIN: std::time::Duration = std::time::Duration::from_secs(15);

/// Whether `command` is a pull's second step, joining the branches.
fn is_join(command: &CommandSpec) -> bool {
    [PullHow::FastForward, PullHow::Merge, PullHow::Rebase]
        .into_iter()
        .any(|how| {
            command.arguments.ends_with(
                &crate::upstream::join_arguments(how)
                    .iter()
                    .map(std::ffi::OsString::from)
                    .collect::<Vec<_>>(),
            )
        })
}

impl DeadlineExecutor {
    /// The limits for a change that its window can cancel, and has waited for
    /// since then. For a review's fetch, it waits longer than for anything
    /// else, as long as one here may take.
    fn for_change(request: &RepositoryRequest, since: BootInstant) -> Option<Self> {
        let limits = Self::for_request(request, since)?;
        if !request.fetches_for_review() {
            return Some(limits);
        }
        // What is left names what was fetched.
        let deadline = since + REVIEW_FETCH_LIMIT + std::time::Duration::from_secs(15);
        Some(Self {
            deadline,
            latest_start: deadline - REVIEW_FETCH_LIMIT / 2,
            per_command: REVIEW_FETCH_LIMIT,
            ..limits
        })
    }

    /// The limits for `request`, when it may take long. Each fits within the
    /// two minutes that the window waits for the device's answer, which it has
    /// done `since` then.
    fn for_request(request: &RepositoryRequest, since: BootInstant) -> Option<Self> {
        use std::time::Duration;
        // A command is capped below the whole budget to leave room for a
        // follow-up check after one times out.
        let (budget, per_command) = match request {
            // A pre-push hook or a large push takes a while. What is left
            // settles what became of one cut off.
            RepositoryRequest::Push(_) | RepositoryRequest::PushCommit { .. } => {
                (Duration::from_secs(110), Duration::from_secs(90))
            }
            // A checkout that can't be read in time is left out.
            RepositoryRequest::Statuses { .. } => {
                (Duration::from_secs(60), Duration::from_secs(20))
            }
            RepositoryRequest::GitHub { .. } | RepositoryRequest::CreatePullRequest { .. } => {
                (Duration::from_secs(90), Duration::from_secs(60))
            }
            // What is left settles what became of it, and takes it off the list.
            RepositoryRequest::Stash { .. } | RepositoryRequest::RestoreStash { .. } => {
                (Duration::from_secs(110), Duration::from_secs(60))
            }
            // The fetch's share; joining gets what is left of the budget.
            RepositoryRequest::Pull { .. } => (Duration::from_secs(110), Duration::from_secs(60)),
            // A review's operation may page through several reads.
            RepositoryRequest::Review { .. } => (Duration::from_secs(100), Duration::from_secs(60)),
            // It replaces only what the window last read, however late it is.
            RepositoryRequest::WriteFile(_) => return None,
            request if request.mutates() => (Duration::from_secs(110), Duration::from_secs(105)),
            _ => return None,
        };
        let deadline = since + budget;
        Some(Self {
            deadline,
            latest_start: deadline - per_command / 2,
            per_command,
            review: matches!(request, RepositoryRequest::Review { .. }),
        })
    }

    fn waited_too_long(&self) -> bool {
        BootInstant::now() > self.latest_start
    }
}

impl cagents::process::ProcessExecutor for DeadlineExecutor {
    fn execute(
        &self,
        command: &cagents::process::CommandSpec,
        cancellation: &cagents::process::CancellationToken,
    ) -> Result<cagents::process::ProcessOutput, cagents::process::ProcessFailure> {
        use cagents::process::{ProcessFailureKind, SystemProcessExecutor, process_failure};
        let remaining = self.deadline.remaining();
        // A join that is cut off has to be undone, so it doesn't start without
        // time for that.
        let join = is_join(command);
        if remaining.is_zero() || (join && remaining < 2 * UNDO_JOIN) {
            return Err(process_failure(
                command,
                ProcessFailureKind::TimedOut,
                "the device ran out of time for this request",
                false,
            ));
        }
        let limit = if join {
            remaining - UNDO_JOIN
        } else {
            remaining.min(self.per_command)
        };
        let mut command = command
            .clone()
            .timeout(command.timeout.map_or(limit, |timeout| timeout.min(limit)));
        if self.review {
            command = confined(&command);
            command.stdout_limit = command.stdout_limit.min(MAX_REVIEW_STDOUT_BYTES);
            command.stderr_limit = command.stderr_limit.min(MAX_REVIEW_STDOUT_BYTES / 4);
        }
        SystemProcessExecutor.execute(&command, cancellation)
    }

    fn out_of_time(&self) -> bool {
        self.deadline.remaining().is_zero()
    }
}
