//! What the agents a conversation started worked on, and what those they
//! started in turn did. The board follows each of them as it does any
//! conversation, so none of their transcripts is read for this, only what was
//! saved of them.

use super::{
    super::{holders, store::Touch},
    Aggregate, BranchLookup, Facts, Observed, Resolved, resolve, saved,
};
use crate::pull_request_signals::{PullRequestKeyOrd, Reference, Relation, RepoKeyOrd};
use std::collections::BTreeMap;

/// The agents of one conversation looked at, the nearest to it first.
pub(super) const AGENTS: usize = 512;
/// The pull requests and branches of theirs kept, the last worked on.
pub(super) const TARGETS: usize = 1024;

/// What a conversation's agents opened, pushed to and edited files for.
#[derive(Debug)]
pub(super) struct Team {
    targets: Vec<Target>,
    /// Which holders it was read with, as they are counted,
    revision: u64,
    /// and the common Git directory of the project it was read for.
    project: Option<String>,
}

#[derive(Debug)]
struct Target {
    reference: Reference,
    made: Aggregate,
    /// When any of them worked on it and how, in Unix milliseconds.
    times: Vec<(u64, Relation)>,
}

impl Team {
    /// What they `made`, for a conversation of `project`, as saved when
    /// holders were counted at `revision`.
    pub(super) fn of(made: Vec<Touch>, project: Option<&str>, revision: u64) -> Self {
        let mut times = BTreeMap::<String, Vec<(u64, Relation)>>::new();
        for touch in made {
            times
                .entry(touch.target)
                .or_default()
                .push((touch.at_unix_ms, touch.relation));
        }
        let mut targets = times
            .into_iter()
            .filter_map(|(target, times)| Some((holders::reference(&target, project)?, times)))
            .collect::<Vec<_>>();
        targets.sort_by_key(|(_, times)| times.iter().map(|(at, _)| *at).max());
        let older = targets.len().saturating_sub(TARGETS);
        Self {
            targets: targets
                .into_iter()
                .skip(older)
                .zip(1..)
                .filter_map(|((reference, times), seen)| {
                    let relation = times.iter().map(|(_, relation)| *relation).min()?;
                    Some(Target {
                        reference,
                        made: Aggregate {
                            relation,
                            by_subagent: true,
                            seen,
                        },
                        times,
                    })
                })
                .collect(),
            revision,
            project: project.map(str::to_owned),
        }
    }

    /// Whether reading it again now, for `project`, could say anything else.
    pub(super) fn is_current(&self, revision: u64, project: Option<&str>) -> bool {
        self.revision == revision && self.project.as_deref() == project
    }

    /// What they worked on, as references to whatever pull requests it was.
    pub(super) fn references<'a>(
        &'a self,
        facts: &'a Facts,
    ) -> impl Iterator<Item = (&'a Reference, &'a Aggregate)> {
        self.targets(facts)
            .map(|target| (&target.reference, &target.made))
    }

    /// All but the default branch, which is everyone's.
    fn targets<'a>(&'a self, facts: &'a Facts) -> impl Iterator<Item = &'a Target> {
        let default = facts
            .project
            .as_ref()
            .and_then(|project| project.local.as_deref()?.default_branch());
        self.targets.iter().filter(move |target| {
            !matches!(&target.reference, Reference::Branch { name, .. }
                if default == Some(name.as_str()))
        })
    }

    /// The pull requests they worked on, and whether GitHub has yet to say
    /// which some of their branches head.
    pub(super) fn pull_requests(
        &self,
        facts: &Facts,
        observed: &BTreeMap<PullRequestKeyOrd, Observed>,
        branches: &BTreeMap<(RepoKeyOrd, String), BranchLookup>,
    ) -> (BTreeMap<PullRequestKeyOrd, Aggregate>, bool) {
        let opened = facts
            .project
            .as_ref()
            .map(|project| saved::Opened::of(project, observed, branches));
        let mut found = BTreeMap::<_, Aggregate>::new();
        let mut waiting = false;
        for target in self.targets(facts) {
            let key = match resolve(&target.reference, facts, branches) {
                Resolved::Key(key) => Some(key),
                Resolved::Branch { .. } => {
                    waiting = true;
                    None
                }
                Resolved::Deferred(_) => None,
                Resolved::Nothing => continue,
            };
            // Of the branch's, one looked up by its number may be known before
            // GitHub has said which the branch heads.
            let made_for = match (&target.reference, &opened) {
                (Reference::Branch { name, .. }, Some(opened)) => opened.of_branch(name),
                _ => key.map(|key| (key, 0..=u64::MAX)).into_iter().collect(),
            };
            for (key, during) in made_for {
                let relation = target
                    .times
                    .iter()
                    .filter(|(at, _)| during.contains(at))
                    .map(|(_, relation)| *relation)
                    .min();
                let Some(relation) = relation else {
                    continue;
                };
                let made = Aggregate {
                    relation,
                    ..target.made
                };
                found
                    .entry(key)
                    .and_modify(|known| known.add(made))
                    .or_insert(made);
            }
        }
        (found, waiting)
    }
}
