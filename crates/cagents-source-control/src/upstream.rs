//! Bringing a branch up to date with the remote branch it tracks.

use cagents::{
    repository::{
        CancellationToken, MutationFailure, MutationOutcome, MutationScope, ProcessExecutor,
        PullHow, RepositoryError, RepositoryService, ValidatedBranchName, ValidationError,
    },
    worktree_cleanup,
};
use std::path::Path;

#[cfg(test)]
mod tests;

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
    match repository.fetch(worktree, remote, false, cancellation) {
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
/// joining is local and may be cut off partway.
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
    let refused = |reason: String| {
        Ok(MutationOutcome::NotApplied {
            failure: MutationFailure::Rejected { reason },
        })
    };
    let _protection = worktree_cleanup::protect(worktree)
        .map_err(|error| ValidationError::Io(error.to_string()))?;
    if let Some(operation) = repository.operation_kind(worktree, cancellation)? {
        return refused(format!(
            "Finish or abort the {} in progress first.",
            operation.noun()
        ));
    }
    let head = repository.symbolic_head(worktree, cancellation)?;
    if head.is_none_or(|head| head.as_str() != branch.full_ref()) {
        return refused(format!("{} is no longer checked out.", branch.as_str()));
    }
    match fetch(repository, worktree, remote, cancellation)? {
        MutationOutcome::Applied { .. } => {}
        outcome => return Ok(outcome),
    }
    let arguments: &[&str] = match how {
        PullHow::FastForward => &["merge", "--ff-only", "@{upstream}"],
        PullHow::Merge => &["merge", "--ff", "--no-edit", "@{upstream}"],
        // Without an upstream argument Git uses the configured one and, as
        // `git pull --rebase` does, leaves out commits the remote dropped.
        PullHow::Rebase => &["rebase"],
    };
    let command = repository
        .running_hooks(repository.git_mutation(worktree, arguments.iter().copied()))
        .env("GIT_EDITOR", "true")
        .env("GIT_SEQUENCE_EDITOR", "true");
    let before = repository.resolve_head(worktree, cancellation)?;
    let outcome = repository.run_mutation(
        &command,
        Vec::new(),
        MutationScope::AllOrNothing,
        cancellation,
    );
    let failure = match outcome {
        MutationOutcome::NotApplied { failure } | MutationOutcome::OutcomeUnknown { failure } => {
            failure
        }
        outcome => return Ok(outcome),
    };
    // A cancelled pull still learns how far it got.
    let observation = &CancellationToken::new();
    if repository.operation_kind(worktree, observation)?.is_some() {
        let conflicted = !cancellation.is_cancelled()
            && !repository
                .run_checked(
                    &repository.git_literal_read(worktree, ["ls-files", "--unmerged", "-z"]),
                    observation,
                )?
                .stdout
                .is_empty();
        return Ok(if conflicted {
            MutationOutcome::Applied { paths: Vec::new() }
        } else {
            MutationOutcome::PartiallyApplied {
                paths: Vec::new(),
                failures: vec![failure],
            }
        });
    }
    // A refusal leaves HEAD where it was. One cut off may have written
    // some files first.
    Ok(
        if cancellation.is_cancelled() || repository.resolve_head(worktree, observation)? != before
        {
            MutationOutcome::OutcomeUnknown { failure }
        } else {
            MutationOutcome::NotApplied { failure }
        },
    )
}
