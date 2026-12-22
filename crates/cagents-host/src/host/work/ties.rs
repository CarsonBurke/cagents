//! Tells the candidate store which branch a worktree is on and which pull
//! requests a branch went into, so that what the person left on either stays
//! with that work once the worktree is used for another branch, or the
//! branch's name for other work.

use super::{Handle, forge, scan};
use crate::{
    github::PullRequest,
    github_identity::PullRequestKey,
    host::candidates::items::{Names, Opened},
    work::{Forge, ItemKey},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

impl Handle {
    /// Files what the person left in `project` under the names its work has by
    /// now. Holds no lock of this service while the candidate store works.
    pub(in crate::host) fn tie_items(&self, project: &Path) {
        let Some(host) = self.0.host.upgrade() else {
            return;
        };
        let Some(candidates) = host.services().candidates() else {
            return;
        };
        let tied = candidates.tie_items(&host, project, || {
            let shared = self.shared();
            let tracked = shared.projects.get(project)?;
            let (local, forge, snapshot) = (
                tracked.local.clone(),
                tracked.forge.clone(),
                tracked.snapshot.clone(),
            );
            drop(shared);
            Some(names(local.as_deref(), &forge, snapshot.as_deref()))
        });
        if let Err(error) = tied {
            // The next scan or poll tries again.
            tracing::warn!(%error, "comments could not be filed under their branch");
        }
    }
}

fn names(local: Option<&scan::Local>, forge: &Forge, snapshot: Option<&forge::Snapshot>) -> Names {
    let checked_out: Vec<_> = local
        .iter()
        .flat_map(|local| &local.worktrees)
        .filter_map(|worktree| Some((&worktree.path, worktree.branch.as_ref()?)))
        .collect();
    let mut checkouts: BTreeMap<_, u32> = BTreeMap::new();
    for (_, branch) in &checked_out {
        *checkouts.entry(*branch).or_default() += 1;
    }
    let branches = checked_out
        .into_iter()
        // Two worktrees with one branch are two items, and only one of them
        // is named by it.
        .filter(|(_, branch)| checkouts[*branch] == 1)
        .map(|(path, branch)| {
            (
                ItemKey::Worktree(path.clone()).storage_key(),
                ItemKey::Branch(branch.clone()).storage_key(),
            )
        })
        .collect();

    let mut pull_requests = BTreeMap::new();
    if let Some(snapshot) = snapshot {
        let heads: BTreeSet<&str> = snapshot
            .pull_requests
            .iter()
            .chain(snapshot.others.values())
            .map(|pull_request| pull_request.head_ref_name.as_str())
            .collect();
        for head in heads {
            let mut from_it: Vec<_> = snapshot.from_branch(head).collect();
            from_it.sort_by_key(|pull_request| pull_request.number);
            let opened = from_it
                .into_iter()
                .filter_map(|pull_request| {
                    Some(Opened {
                        canonical: PullRequestKey::from_url(pull_request.url.as_str())
                            .ok()?
                            .canonical(),
                        until_unix_ms: until(forge, snapshot, pull_request)?,
                    })
                })
                .collect();
            pull_requests.insert(ItemKey::Branch(head.to_owned()).storage_key(), opened);
        }
    }
    Names {
        branches,
        pull_requests,
    }
}

/// When `pull_request` was finished, or last known not to be. `None` when
/// nobody knows, so that nothing ends up with it by mistake.
fn until(forge: &Forge, snapshot: &forge::Snapshot, pull_request: &PullRequest) -> Option<u64> {
    if pull_request.state.0 != "OPEN" {
        let finished = pull_request
            .closed_at
            .as_deref()
            .or(pull_request.merged_at.as_deref())?;
        let finished: jiff::Timestamp = finished.parse().ok()?;
        return u64::try_from(finished.as_millisecond()).ok();
    }
    let read = snapshot.read_of(pull_request).map(|read| read.at_unix_ms);
    match forge {
        // A sync confirms the person's own listing, and no lookup.
        Forge::Synced { at_unix_ms, .. } if !snapshot.is_other(pull_request) => {
            read.max(Some(*at_unix_ms))
        }
        _ => read,
    }
}

#[cfg(test)]
mod tests;
