//! Tells the candidate store which pull requests each branch went into, so
//! that a comment on a branch stays with that work once the branch's name is
//! used for something else.

use super::{Handle, forge};
use crate::{
    github::PullRequest,
    github_identity::PullRequestKey,
    host::candidates::items::{Opened, OpenedFrom},
    work::{Forge, ItemKey},
};
use std::{collections::BTreeSet, path::Path};

impl Handle {
    /// Files the comments on branches of `project` under their pull requests.
    /// Holds no lock of this service while the candidate store works.
    pub(super) fn tie_items(&self, project: &Path) {
        let Some(host) = self.0.host.upgrade() else {
            return;
        };
        let Some(candidates) = host.services().candidates() else {
            return;
        };
        let tied = candidates.tie_items(&host, project, || {
            let known = self
                .shared()
                .projects
                .get(project)
                .and_then(|tracked| Some((tracked.forge.clone(), tracked.snapshot.clone()?)));
            known.map_or_else(OpenedFrom::new, |(forge, snapshot)| {
                opened_from(&forge, &snapshot)
            })
        });
        if let Err(error) = tied {
            // The next poll tries again.
            tracing::warn!(%error, "comments could not be filed under their pull request");
        }
    }
}

fn opened_from(forge: &Forge, snapshot: &forge::Snapshot) -> OpenedFrom {
    let heads: BTreeSet<&str> = snapshot
        .pull_requests
        .iter()
        .chain(snapshot.others.values())
        .map(|pull_request| pull_request.head_ref_name.as_str())
        .collect();
    heads
        .into_iter()
        .map(|head| {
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
            (ItemKey::Branch(head.to_owned()).storage_key(), opened)
        })
        .collect()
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
