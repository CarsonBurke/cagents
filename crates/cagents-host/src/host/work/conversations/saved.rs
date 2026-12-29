//! The edits a conversation made on each branch, as the daemon saved them
//! while it could still see which branch they were on. A transcript names
//! only the file, so once a worktree is removed or has another branch, this
//! alone says which pull request an edit in it was for.

use super::{
    super::store::Touch, Aggregate, BranchLookup, Newest, Observed, ProjectFacts, REFERENCES,
    TEAM_SEEN, bases, finished_at, newest,
};
use crate::{
    pull_request_signals::{PullRequestKeyOrd, Reference, Relation, RepoKeyOrd},
    work::PullRequestState,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    ops::RangeInclusive,
};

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
                .zip(TEAM_SEEN + 1..)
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

    /// The pull requests these edits were made for.
    pub(super) fn made_for(
        &self,
        project: &ProjectFacts,
        observed: &BTreeMap<PullRequestKeyOrd, Observed>,
        branches: &BTreeMap<(RepoKeyOrd, String), BranchLookup>,
    ) -> BTreeMap<PullRequestKeyOrd, Aggregate> {
        let opened = Opened::of(project, observed, branches);
        let mut found = BTreeMap::new();
        for on in &self.0 {
            for (key, during) in opened.of_branch(&on.name) {
                let mut by_subagent = on
                    .times
                    .iter()
                    .filter(|(at, _)| during.contains(at))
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
            }
        }
        found
    }
}

/// The pull requests known to have been opened from a project's branches.
pub(super) struct Opened<'a> {
    project: &'a ProjectFacts,
    observed: &'a BTreeMap<PullRequestKeyOrd, Observed>,
    branches: &'a BTreeMap<(RepoKeyOrd, String), BranchLookup>,
    /// The numbers of the finished ones looked up themselves, by branch. One
    /// that has left the board's listing is known only from these.
    looked_up: BTreeMap<&'a str, Vec<u64>>,
}

impl<'a> Opened<'a> {
    pub(super) fn of(
        project: &'a ProjectFacts,
        observed: &'a BTreeMap<PullRequestKeyOrd, Observed>,
        branches: &'a BTreeMap<(RepoKeyOrd, String), BranchLookup>,
    ) -> Self {
        let mut looked_up = BTreeMap::<&str, Vec<u64>>::new();
        if let Some(snapshot) = project.snapshot.as_deref() {
            let repository = RepoKeyOrd::from(&snapshot.repository);
            // As the listing's are only of its remotes' branches.
            let of_project = |head: &&bases::Branch| {
                snapshot
                    .remotes
                    .iter()
                    .any(|remote| head.repository.same_repository(remote))
            };
            // One that was open when it was read may have finished since, and its
            // branch's name been used again. The listing and the branch's own
            // lookup say which is open now.
            let finished = |read: &Observed| {
                (read.pull_request.as_ref())
                    .is_some_and(|found| found.state != PullRequestState::Open)
            };
            for (key, read) in observed {
                if key.repository == repository
                    && finished(read)
                    && let Some(head) = read.head_branch.as_ref().filter(of_project)
                {
                    looked_up.entry(&head.name).or_default().push(key.number);
                }
            }
        }
        Self {
            project,
            observed,
            branches,
            looked_up,
        }
    }

    /// Those opened from `branch`, each with the times between which work on
    /// the branch was for it. Work is for the first of them to merge or close
    /// after it, or else for the open one: the branch's name may have been
    /// used again since. A finished one whose end GitHub has not said is left
    /// out.
    pub(super) fn of_branch(&self, branch: &str) -> Vec<(PullRequestKeyOrd, RangeInclusive<u64>)> {
        let Some(repository) = self.project.repository().map(RepoKeyOrd::from) else {
            return Vec::new();
        };
        let numbers = self
            .project
            .snapshot
            .iter()
            .flat_map(|snapshot| snapshot.of_branch(branch))
            .map(|pull_request| pull_request.number)
            .chain(
                self.branches
                    .get(&(repository.clone(), branch.to_owned()))
                    .and_then(|lookup| lookup.number),
            )
            .chain(self.looked_up.get(branch).into_iter().flatten().copied())
            .collect::<BTreeSet<_>>();
        let mut since = 0;
        let mut found = Vec::new();
        for number in numbers {
            let key = PullRequestKeyOrd {
                repository: repository.clone(),
                number,
            };
            let (open, finished) = match newest(Some(self.project), &key, self.observed) {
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
            found.push((key, since + 1..=until));
            if !open {
                since = since.max(until);
            }
        }
        found
    }
}
