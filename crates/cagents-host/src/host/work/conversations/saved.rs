//! The edits a conversation made on each branch, as the daemon saved them
//! while it could still see which branch they were on. A transcript names
//! only the file, so once a worktree is removed or has another branch, this
//! alone says which pull request an edit in it was for.

use super::{
    super::store::Touch, Aggregate, BranchLookup, Newest, Observed, ProjectFacts, REFERENCES,
    finished_at, newest,
};
use crate::{
    pull_request_signals::{PullRequestKeyOrd, Reference, Relation, RepoKeyOrd},
    work::PullRequestState,
};
use std::collections::{BTreeMap, BTreeSet};

/// A conversation's saved edits, by the branch they were made on.
#[derive(Debug, Default)]
pub(super) struct Edits(Vec<OnBranch>);

#[derive(Debug)]
struct OnBranch {
    branch: Reference,
    name: String,
    edited: Aggregate,
    /// When each was made, and whether by a subagent.
    times: Vec<(u64, bool)>,
}

impl Edits {
    /// `touches` on the branches whose targets start with `project`, at most
    /// [`REFERENCES`] of them, the most recently edited.
    pub(super) fn of(touches: Vec<Touch>, project: &str) -> Self {
        let mut branches = BTreeMap::<String, Vec<(u64, bool)>>::new();
        for touch in touches {
            if let Some(name) = touch.target.strip_prefix(project) {
                branches
                    .entry(name.to_owned())
                    .or_default()
                    .push((touch.at_unix_ms, touch.by_subagent));
            }
        }
        let mut branches = branches.into_iter().collect::<Vec<_>>();
        branches.sort_by_cached_key(|(_, times)| times.iter().map(|(at, _)| *at).max());
        let older = branches.len().saturating_sub(REFERENCES);
        Self(
            branches
                .into_iter()
                .skip(older)
                .zip(1..)
                .map(|((name, times), seen)| OnBranch {
                    branch: Reference::Branch {
                        repository: None,
                        name: name.clone(),
                    },
                    name,
                    edited: Aggregate {
                        relation: Relation::Edited,
                        by_subagent: times.iter().all(|(_, by_subagent)| *by_subagent),
                        seen,
                    },
                    times,
                })
                .collect(),
        )
    }

    /// The branches, as references to whatever pull requests they head.
    pub(super) fn references(&self) -> impl Iterator<Item = (&Reference, &Aggregate)> {
        self.0.iter().map(|on| (&on.branch, &on.edited))
    }

    /// The pull requests these edits were made for. An edit is for the first
    /// of its branch's pull requests to merge or close after it, or else for
    /// the open one: the branch's name may have been used again since. A
    /// finished one whose end GitHub has not said gets none.
    pub(super) fn made_for(
        &self,
        project: &ProjectFacts,
        observed: &BTreeMap<PullRequestKeyOrd, Observed>,
        branches: &BTreeMap<(RepoKeyOrd, String), BranchLookup>,
    ) -> BTreeMap<PullRequestKeyOrd, Aggregate> {
        let mut found = BTreeMap::new();
        let Some(repository) = project.repository().map(RepoKeyOrd::from) else {
            return found;
        };
        for on in &self.0 {
            let numbers = project
                .snapshot
                .iter()
                .flat_map(|snapshot| snapshot.of_branch(&on.name))
                .map(|pull_request| pull_request.number)
                .chain(
                    branches
                        .get(&(repository.clone(), on.name.clone()))
                        .and_then(|lookup| lookup.number),
                )
                .collect::<BTreeSet<_>>();
            let mut since = 0;
            for number in numbers {
                let key = PullRequestKeyOrd {
                    repository: repository.clone(),
                    number,
                };
                let (open, finished) = match newest(Some(project), &key, observed) {
                    Some(Newest::Listed(found)) => (found.state.0 == "OPEN", finished_at(found)),
                    Some(Newest::Observed(observation, found)) => (
                        found.state == PullRequestState::Open,
                        observation.finished_at_unix_ms,
                    ),
                    None => continue,
                };
                let until = if open { Some(u64::MAX) } else { finished };
                let Some(until) = until else {
                    continue;
                };
                let mut by_subagent = on
                    .times
                    .iter()
                    .filter(|(at, _)| (since + 1..=until).contains(at))
                    .map(|(_, by_subagent)| *by_subagent)
                    .peekable();
                if by_subagent.peek().is_some() {
                    found.insert(
                        key,
                        Aggregate {
                            by_subagent: by_subagent.all(|by_subagent| by_subagent),
                            ..on.edited
                        },
                    );
                }
                if !open {
                    since = since.max(until);
                }
            }
        }
        found
    }
}
