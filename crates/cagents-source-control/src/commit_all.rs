//! Committing every listed change at once, while nothing is staged.

use cagents::repository::{
    CancellationToken, ChangeArea, CommitOutcome, CommitRequest, MutationOutcome, PathSelection,
    RepositoryReply, RepositoryRequest, ShownCheckout, SnapshotOptions, SnapshotRead, StageRequest,
    UnstageRequest,
};
use std::path::{Path, PathBuf};

/// How far a "commit everything" got.
pub enum CommitAll {
    /// It was refused before anything changed, for the reason given.
    Refused(String),
    /// Not everything could be staged, so nothing was committed.
    NotStaged(Result<MutationOutcome, String>),
    /// Git was asked to commit.
    Ran(Result<CommitOutcome, String>),
    /// Git was asked to commit and didn't, and what was staged for it may
    /// still be: taking it back failed too.
    LeftStaged(Result<CommitOutcome, String>),
}

/// Stages `selection` and commits it by asking `ask`, for a person who saw the
/// checkout as `shown`.
///
/// The person saw nothing staged, which made everything the thing to commit.
/// What was staged since, here or in a terminal, is a choice this would run
/// over, so the index is read again first. A commit that wasn't made leaves
/// the index as it was: otherwise the next try would commit what is staged
/// now, without the fix a failing hook asked for.
pub fn commit_all(
    worktree: PathBuf,
    message: String,
    selection: Vec<PathSelection>,
    shown: Option<ShownCheckout>,
    cancellation: &CancellationToken,
    mut ask: impl FnMut(RepositoryRequest, &CancellationToken) -> Result<RepositoryReply, String>,
) -> CommitAll {
    let read = ask(
        RepositoryRequest::Snapshot {
            worktree: worktree.clone(),
            options: SnapshotOptions {
                untracked_changes: false,
                untracked_files: false,
            },
            previous: None,
            files: false,
            ignored: false,
        },
        cancellation,
    )
    .and_then(RepositoryReply::into_snapshot);
    match read {
        Err(error) => return CommitAll::Refused(error),
        Ok(SnapshotRead::Changed { snapshot, .. })
            if snapshot.operation.is_some()
                || snapshot.status.entries.iter().any(|entry| {
                    matches!(entry.area, ChangeArea::Staged | ChangeArea::Conflict)
                }) =>
        {
            return CommitAll::Refused(
                "What is staged has changed. Check the list, then commit again.".into(),
            );
        }
        Ok(_) => {}
    }
    let staged = ask(
        RepositoryRequest::Stage(StageRequest {
            worktree: worktree.clone(),
            selection: selection.clone(),
        }),
        cancellation,
    )
    .and_then(RepositoryReply::into_mutation);
    if !matches!(staged, Ok(MutationOutcome::Applied { .. })) {
        if matches!(staged, Ok(MutationOutcome::PartiallyApplied { .. })) {
            unstage(&worktree, &selection, &mut ask);
        }
        return CommitAll::NotStaged(staged);
    }
    let committed = ask(
        RepositoryRequest::Commit {
            request: CommitRequest {
                worktree: worktree.clone(),
                message,
            },
            amend: false,
            amends: None,
            shown,
        },
        cancellation,
    )
    .and_then(RepositoryReply::into_commit);
    // An error means that Git never began. A commit whose answer was lost is
    // an unknown outcome instead: it may still be running, so its index must
    // be left alone.
    let made_none = matches!(committed, Ok(CommitOutcome::NotCreated { .. }) | Err(_));
    if made_none && !unstage(&worktree, &selection, &mut ask) {
        return CommitAll::LeftStaged(committed);
    }
    CommitAll::Ran(committed)
}

/// Whether nothing of `selection` is staged any more. Cancelling the commit
/// doesn't stop this.
fn unstage(
    worktree: &Path,
    selection: &[PathSelection],
    ask: &mut impl FnMut(RepositoryRequest, &CancellationToken) -> Result<RepositoryReply, String>,
) -> bool {
    let unstaged = ask(
        RepositoryRequest::Unstage(UnstageRequest {
            worktree: worktree.to_owned(),
            selection: selection.to_owned(),
        }),
        &CancellationToken::default(),
    )
    .and_then(RepositoryReply::into_mutation);
    matches!(unstaged, Ok(MutationOutcome::Applied { .. }))
}

#[cfg(all(test, target_os = "linux"))]
mod tests;
