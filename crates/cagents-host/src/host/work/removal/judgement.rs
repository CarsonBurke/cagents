//! What a removal's inspection leaves open: whether landed work is in the
//! default branch, whether something waits in the stash, whether the branch is
//! still merged into, and which ignored folders matter. The dialog, `cagents
//! work rm` and the automatic deletion all go by these.
use super::{PullRequests, analysis, landing};
use crate::{
    repository::{CancellationToken, RepositoryService},
    worktree_content::Inspection,
    worktree_deletion::Judgement,
};

/// Judges what `inspection` found, with the project's pull requests as last
/// read. What can't be read is a reason of its own to keep the branch, unless
/// somebody asks for it to go.
pub(super) fn judge(
    pull_requests: &PullRequests,
    inspection: &Inspection,
    cancellation: &CancellationToken,
) -> Judgement {
    let repository = RepositoryService::system("git");
    let snapshot = pull_requests
        .as_ref()
        .ok()
        .and_then(|snapshot| snapshot.as_deref());
    Judgement {
        stash: stashed(&repository, inspection, cancellation),
        // A review says this in its content, which its token binds.
        discarded: None,
        copies: None,
        elsewhere: landing::elsewhere(snapshot, inspection, cancellation)
            .unwrap_or_else(|error| Some(format!("the default branch can't be read: {error}"))),
        base_of: snapshot
            .zip(inspection.branch.as_deref())
            .and_then(|(snapshot, branch)| snapshot.merging_into(branch)),
        unread: inspection
            .branch
            .as_ref()
            .and(pull_requests.as_ref().err())
            .map(|unread| (*unread).to_owned()),
        disposable: repository
            .disposable_ignored_directories(&inspection.path, cancellation)
            .inspect_err(|error| {
                tracing::warn!(%error, "the project's list of disposable folders can't be read");
            })
            .ok(),
    }
}

/// Whether changes made in the inspected worktree wait in the stash, where
/// nobody might think to look once it is gone.
pub(super) fn stashed(
    repository: &RepositoryService,
    inspection: &Inspection,
    cancellation: &CancellationToken,
) -> Option<String> {
    let been_at = crate::project_location::git_directories(&inspection.path)
        .ok_or_else(|| "its Git directory can't be found".to_owned())
        .and_then(|git| analysis::been_at(&git.private));
    let mut been_at = match been_at {
        Ok(been_at) => been_at,
        Err(error) => return Some(format!("the commits it was at can't be read: {error}")),
    };
    been_at.extend(
        inspection
            .head
            .as_ref()
            .map(|head| head.clone().into_bytes()),
    );
    match repository.has_stashed_work(
        &inspection.path,
        inspection.branch.as_deref(),
        &been_at,
        cancellation,
    ) {
        Ok(false) => None,
        Ok(true) => Some("it has changes stashed on its branch".to_owned()),
        Err(error) => Some(format!("the stash can't be read: {error}")),
    }
}
