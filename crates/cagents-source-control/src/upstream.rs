//! Bringing a branch up to date with the remote branch it tracks.

use crate::replaced_folders::{self, RAW_WRITTEN, Written, listing, written};
use cagents::{
    process::CommandSpec,
    repository::{
        CancellationToken, MutationFailure, MutationOutcome, MutationScope, OperationKind,
        ProcessExecutor, PullHow, REMOTE_FETCHES, RepoPath, RepositoryError, RepositoryService,
        ValidatedBranchName, ValidationError,
    },
    worktree_cleanup,
};
use std::{
    collections::BTreeSet,
    ffi::OsStr,
    path::Path,
    sync::mpsc,
    time::{Duration, Instant},
};

#[cfg(test)]
mod tests;

/// How long joining a branch with its upstream goes on once the user has
/// cancelled. Git's own part is done well within it; a hook may never be.
const JOIN_GRACE: Duration = Duration::from_secs(10);

/// Reads what `remote` holds now into its tracking branches. Nothing checked
/// out changes.
pub fn fetch<E: ProcessExecutor>(
    repository: &RepositoryService<E>,
    worktree: &Path,
    remote: &str,
    cancellation: &CancellationToken,
) -> Result<MutationOutcome, RepositoryError> {
    let _protection = worktree_cleanup::protect(worktree)
        .map_err(|error| ValidationError::Io(error.to_string()))?;
    let fetched = repository
        .common_dir(worktree, cancellation)
        .and_then(|common_dir| {
            // Without a turn it was cancelled, which the fetch then reports.
            let _turn = REMOTE_FETCHES.lock_unless_cancelled(&common_dir, cancellation);
            repository.fetch(worktree, remote, false, cancellation)
        });
    match fetched {
        Ok(()) => Ok(MutationOutcome::Applied { paths: Vec::new() }),
        Err(RepositoryError::Process(failure)) => Ok(MutationOutcome::NotApplied {
            failure: failure.into(),
        }),
        Err(error) => Err(error),
    }
}

/// Fetches `remote`, then joins `branch` with its upstream as `how` says.
///
/// `git pull` in two steps, because stopping them means different things: a
/// fetch waits on the network and has changed nothing checked out, while
/// joining is local and cannot be stopped anywhere without leaving part of it
/// behind. So cancelling stops the fetch, and lets Git finish a join.
///
/// Stopping at a conflict is how Git asks for help, so it is applied: the
/// next snapshot shows the operation and its conflicted files.
pub fn pull<E: ProcessExecutor>(
    repository: &RepositoryService<E>,
    worktree: &Path,
    remote: &str,
    branch: &ValidatedBranchName,
    how: PullHow,
    cancellation: &CancellationToken,
) -> Result<MutationOutcome, RepositoryError> {
    pull_with_grace(
        repository,
        worktree,
        remote,
        branch,
        how,
        JOIN_GRACE,
        cancellation,
    )
}

fn pull_with_grace<E: ProcessExecutor>(
    repository: &RepositoryService<E>,
    worktree: &Path,
    remote: &str,
    branch: &ValidatedBranchName,
    how: PullHow,
    grace: Duration,
    cancellation: &CancellationToken,
) -> Result<MutationOutcome, RepositoryError> {
    let _protection = worktree_cleanup::protect(worktree)
        .map_err(|error| ValidationError::Io(error.to_string()))?;
    if let Some(refusal) = refusal(repository, worktree, branch, cancellation)? {
        return Ok(refusal);
    }
    match fetch(repository, worktree, remote, cancellation)? {
        MutationOutcome::Applied { .. } => {}
        outcome => return Ok(outcome),
    }
    // The network may have taken minutes, in which an agent or a terminal
    // could have moved the worktree on.
    if let Some(refusal) = refusal(repository, worktree, branch, cancellation)? {
        return Ok(refusal);
    }
    if how != PullHow::FastForward
        && repository.upstream_replaced(worktree, branch, cancellation)? > 0
    {
        return Ok(rejected(format!(
            "The remote branch still has commits that {} replaced, as amending or rebasing does. Pulling would bring them back.",
            branch.as_str()
        )));
    }
    let command = repository
        .running_hooks(repository.git_mutation(worktree, join_arguments(how).iter().copied()))
        .env("GIT_EDITOR", "true")
        .env("GIT_SEQUENCE_EDITOR", "true");
    let before = repository.resolve_head(worktree, cancellation)?;
    let upstream = repository.run_checked(
        &repository.git_literal_read(worktree, ["rev-parse", "--verify", "@{upstream}"]),
        cancellation,
    )?;
    let upstream = String::from_utf8_lossy(&upstream.stdout).trim().to_owned();
    if cancellation.is_cancelled() {
        return Ok(rejected("It was cancelled.".into()));
    }
    let files = written_by_joining(repository, worktree, &upstream, how, cancellation)?;
    if let Some(refusal) =
        replaced_folders::refusal(repository, worktree, "Pulling", &files, cancellation)?
    {
        return Ok(refusal);
    }
    let replaced = ignored_in_the_way(repository, worktree, &files, cancellation)?;
    if let Some(path) = replaced.first() {
        return Ok(rejected(format!(
            "Git ignores {path} here, and pulling would replace it with a file from the commits. Move yours away first."
        )));
    }
    let outcome = join(repository, &command, grace, cancellation);
    // A cancelled pull still learns how far it got.
    let observation = &CancellationToken::new();
    match outcome {
        // Git ended by itself.
        MutationOutcome::NotApplied { failure } => {
            if repository.operation_kind(worktree, observation)?.is_some() {
                let unmerged = repository.run_checked(
                    &repository.git_literal_read(worktree, ["ls-files", "--unmerged", "-z"]),
                    observation,
                )?;
                return Ok(if unmerged.stdout.is_empty() {
                    MutationOutcome::PartiallyApplied {
                        paths: Vec::new(),
                        failures: vec![failure],
                    }
                } else {
                    MutationOutcome::Applied { paths: Vec::new() }
                });
            }
            Ok(
                if repository.resolve_head(worktree, observation)? == before {
                    MutationOutcome::NotApplied { failure }
                } else {
                    MutationOutcome::OutcomeUnknown { failure }
                },
            )
        }
        // It was cut off. Continuing a rebase stopped inside a commit skips
        // that commit, so what was begun is undone rather than offered.
        MutationOutcome::OutcomeUnknown { failure } => {
            // Git runs the last hook once the branch has moved, and for a
            // merge before it clears away what `--abort` looks for. The
            // branch is asked and not HEAD, which a rebase detaches.
            let joined = || -> Result<bool, RepositoryError> {
                let lacking = format!("^{}", branch.full_ref());
                let missing = repository.run_checked(
                    &repository.git_literal_read(
                        worktree,
                        ["rev-list", "--max-count=1", &upstream, &lacking],
                    ),
                    observation,
                )?;
                Ok(missing.stdout.is_empty())
            };
            let hook_stopped = || MutationOutcome::PartiallyApplied {
                paths: Vec::new(),
                failures: vec![MutationFailure::Rejected {
                    reason: "The commits are in. A hook that runs after them was stopped early."
                        .into(),
                }],
            };
            let changed = || -> Result<bool, RepositoryError> {
                let status = repository.run_checked(
                    &repository.git_literal_read(
                        worktree,
                        [
                            "status",
                            "--porcelain",
                            "--untracked-files=no",
                            "--ignore-submodules=dirty",
                        ],
                    ),
                    observation,
                )?;
                Ok(!status.stdout.is_empty())
            };
            let left = |reason: String, failure| MutationOutcome::PartiallyApplied {
                paths: Vec::new(),
                failures: vec![MutationFailure::Rejected { reason }, failure],
            };
            let Some(operation) = repository.operation_kind(worktree, observation)? else {
                return Ok(if joined()? {
                    hook_stopped()
                } else if how == PullHow::Merge && changed()? {
                    // Git runs one hook with the merge staged and nothing
                    // yet that says a merge is going on. What else is staged
                    // can't be told apart, so it isn't taken out here.
                    left(
                        "The merge was stopped before Git recorded it, so the remote’s changes may be staged as if they were yours. Don’t commit them: in a terminal, “git reset --merge” removes them, along with anything else that is staged, so keep a copy of that first.".into(),
                        failure,
                    )
                } else {
                    MutationOutcome::OutcomeUnknown { failure }
                });
            };
            // Aborting a rebase resets every tracked file. It began without
            // changes, so any there are now may be someone's work.
            if operation == OperationKind::Rebase && changed()? {
                return Ok(left(
                    "The rebase was stopped partway. It wasn’t undone, because there are changes that undoing would reset. They may only be from the commit it was writing, or someone’s own. Keep what you need of them, then abort the rebase rather than continuing it, which could lose a commit.".into(),
                    failure,
                ));
            }
            let undone = repository.run_mutation(
                &repository.git_mutation(worktree, [operation.command(), "--abort"]),
                Vec::new(),
                MutationScope::AllOrNothing,
                observation,
            );
            Ok(match undone {
                MutationOutcome::Applied { .. } if joined()? => hook_stopped(),
                MutationOutcome::Applied { .. } => MutationOutcome::NotApplied { failure },
                MutationOutcome::NotApplied { failure: undoing }
                | MutationOutcome::OutcomeUnknown { failure: undoing } => {
                    MutationOutcome::PartiallyApplied {
                        paths: Vec::new(),
                        failures: vec![
                            MutationFailure::Rejected {
                                reason: format!(
                                    "Abort the {} rather than continuing it, which could lose a commit.",
                                    operation.noun()
                                ),
                            },
                            failure,
                            undoing,
                        ],
                    }
                }
                outcome => outcome,
            })
        }
        outcome => Ok(outcome),
    }
}

/// How Git joins the branch checked out with its upstream.
///
/// The user's settings for either command could stash uncommitted work around
/// it, and leave conflict markers in that work with nothing to abort.
pub(crate) fn join_arguments(how: PullHow) -> &'static [&'static str] {
    match how {
        PullHow::FastForward => &["merge", "--no-autostash", "--ff-only", "@{upstream}"],
        PullHow::Merge => &[
            "merge",
            "--no-autostash",
            "--ff",
            "--no-edit",
            "@{upstream}",
        ],
        // The other backend, which the user may have set, can be cut off with
        // HEAD detached and nothing for `--abort` to go by. And Git may judge
        // from the reflog that the remote dropped some of these commits, and
        // leave them out without saying so.
        PullHow::Rebase => &[
            "rebase",
            "--merge",
            "--no-autostash",
            "--no-fork-point",
            "@{upstream}",
        ],
    }
}

/// What joining with `upstream` puts where HEAD has nothing, or something of
/// another type.
fn written_by_joining<E: ProcessExecutor>(
    repository: &RepositoryService<E>,
    worktree: &Path,
    upstream: &str,
    how: PullHow,
    cancellation: &CancellationToken,
) -> Result<Vec<Written>, RepositoryError> {
    let mut arguments = vec!["diff-tree", "-r"];
    arguments.extend(RAW_WRITTEN);
    arguments.extend(["HEAD", upstream]);
    let listed = listing(
        repository,
        repository.git_literal_read(worktree, arguments),
        cancellation,
    )?;
    let mut files: Vec<Written> = written(&listed).collect();
    if how == PullHow::Merge {
        files = changed_since_merge_base(repository, worktree, upstream, files, cancellation)?;
    }
    if how == PullHow::Rebase {
        // Its commits are applied one by one, and a file that one of them
        // adds is written even if a later one stops tracking it.
        let excluded = format!("^{upstream}");
        let mut arguments = vec![
            "log",
            cagents::repository::git_read::NO_SIGNATURES,
            "--root",
            "--format=",
        ];
        arguments.extend(RAW_WRITTEN);
        arguments.extend(["HEAD", &excluded]);
        let replayed = listing(
            repository,
            repository.git_literal_read(worktree, arguments),
            cancellation,
        )?;
        files.extend(written(&replayed));
    }
    Ok(files)
}

/// Files Git ignores here that `files` would replace: it guards other
/// untracked files, but takes an ignored one to be expendable.
fn ignored_in_the_way<E: ProcessExecutor>(
    repository: &RepositoryService<E>,
    worktree: &Path,
    files: &[Written],
    cancellation: &CancellationToken,
) -> Result<Vec<RepoPath>, RepositoryError> {
    // What is there already, or a file where the new one needs a folder.
    let taken: BTreeSet<&Path> = files
        .iter()
        .filter(|file| file.added)
        .filter_map(|file| {
            let path = file.path.as_path();
            path.ancestors().find(|at| {
                !at.as_os_str().is_empty()
                    && worktree
                        .join(at)
                        .symlink_metadata()
                        .is_ok_and(|found| *at == path || !found.is_dir())
            })
        })
        .collect();
    let taken: Vec<&Path> = taken.into_iter().collect();
    let mut ignored = Vec::new();
    for batch in taken.chunks(64) {
        let arguments = [
            "ls-files",
            "--others",
            "--ignored",
            "--exclude-standard",
            "-z",
            "--",
        ];
        let listed = listing(
            repository,
            repository.git_literal_read(
                worktree,
                arguments
                    .into_iter()
                    .map(OsStr::new)
                    .chain(batch.iter().map(|path| path.as_os_str())),
            ),
            cancellation,
        )?;
        ignored.extend(
            listed
                .split(|byte| *byte == 0)
                .filter_map(|name| RepoPath::from_bytes(name).ok()),
        );
    }
    Ok(ignored)
}

/// Those of `files`, which `upstream` has and HEAD doesn't, that a merge
/// writes. One that is the same in the merge base is gone because this side
/// removed or stopped tracking it, which the merge keeps. Git merges several
/// merge bases into one that no commit holds, so all of them count then.
fn changed_since_merge_base<E: ProcessExecutor>(
    repository: &RepositoryService<E>,
    worktree: &Path,
    upstream: &str,
    mut files: Vec<Written>,
    cancellation: &CancellationToken,
) -> Result<Vec<Written>, RepositoryError> {
    if files.is_empty() {
        return Ok(files);
    }
    let command = repository.git_literal_read(worktree, ["merge-base", "--all", "HEAD", upstream]);
    let bases = repository.run(&command, cancellation)?;
    // Git exits with 1 where there is none, and merges nothing then.
    if !bases.success {
        return Ok(files);
    }
    let bases = String::from_utf8_lossy(&bases.stdout);
    let mut bases = bases.split_whitespace();
    let (Some(base), None) = (bases.next(), bases.next()) else {
        return Ok(files);
    };
    let listed = listing(
        repository,
        repository.git_literal_read(
            worktree,
            [
                "diff-tree",
                "-r",
                "-z",
                "--name-only",
                "--no-renames",
                base,
                upstream,
            ],
        ),
        cancellation,
    )?;
    let changed: BTreeSet<_> = listed.split(|byte| *byte == 0).collect();
    files.retain(|file| changed.contains(file.path.as_bytes()));
    Ok(files)
}

fn rejected(reason: String) -> MutationOutcome {
    MutationOutcome::NotApplied {
        failure: MutationFailure::Rejected { reason },
    }
}

/// Why `branch` can't be joined with anything now.
fn refusal<E: ProcessExecutor>(
    repository: &RepositoryService<E>,
    worktree: &Path,
    branch: &ValidatedBranchName,
    cancellation: &CancellationToken,
) -> Result<Option<MutationOutcome>, RepositoryError> {
    if let Some(operation) = repository.operation_kind(worktree, cancellation)? {
        return Ok(Some(rejected(format!(
            "Finish or abort the {} in progress first.",
            operation.noun()
        ))));
    }
    let head = repository.symbolic_head(worktree, cancellation)?;
    Ok(head
        .is_none_or(|head| head.as_str() != branch.full_ref())
        .then(|| rejected(format!("{} is no longer checked out.", branch.as_str()))))
}

/// Runs `command` to its end, or until `grace` after `cancellation`.
fn join<E: ProcessExecutor>(
    repository: &RepositoryService<E>,
    command: &CommandSpec,
    grace: Duration,
    cancellation: &CancellationToken,
) -> MutationOutcome {
    const POLL: Duration = Duration::from_millis(50);
    let stop = &CancellationToken::new();
    let (running, ended) = mpsc::channel::<()>();
    std::thread::scope(|scope| {
        scope.spawn(move || {
            let mut deadline = None;
            while ended.recv_timeout(POLL) == Err(mpsc::RecvTimeoutError::Timeout) {
                if cancellation.is_cancelled()
                    && Instant::now() >= *deadline.get_or_insert_with(|| Instant::now() + grace)
                {
                    stop.cancel();
                    return;
                }
            }
        });
        let outcome =
            repository.run_mutation(command, Vec::new(), MutationScope::AllOrNothing, stop);
        drop(running);
        outcome
    })
}
