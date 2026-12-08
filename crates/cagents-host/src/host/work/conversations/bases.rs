//! The pull request an edited worktree's branch was made from, when the
//! branch heads none of its own: reworking someone else's pull request on a
//! local branch named for the rework, say. The branch's name says nothing
//! about the pull request then, but its commits do. Of the open pull requests
//! of the project's own repository the conversation named, the worktree
//! builds on one whose commits beyond the default branch it shares, so the
//! Work section lists that pull request with the worktree as where the
//! conversation worked on it, rather than a bare branch that suggests there
//! is no pull request. Sharing commits, rather than holding the head, keeps
//! the pull request listed when its author pushes again after the branch was
//! made, and when the rework is pushed to it.

use super::{
    BranchLookup, Edit, Facts, Newest, Observed, ProjectFacts, Resolved, Watched, bare_elsewhere,
    edited, newest, numbered_elsewhere, resolve,
};
use crate::{
    github_identity::GitHubRepoKey,
    pull_request_signals::{PullRequestKeyOrd, Reference, RepoKeyOrd},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

/// How long a commit Git could not answer for, such as a pull request head
/// not fetched here, waits before it is asked about again.
const UNANSWERED_FOR: Duration = Duration::from_secs(60);

/// Git's answer for a worktree's commit against a pull request's head, by
/// (pull request head, worktree head). Commits never change, so an answer
/// stands for as long as the pair is wanted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Containment {
    /// The worktree's commit has `ahead` commits the pull request's head
    /// lacks, and lacks `behind` of the head's.
    Answered { ahead: u32, behind: u32 },
    /// Git could not answer when asked `at` this instant. `absent` when it
    /// does not have the pull request's head: pushed from elsewhere, as to
    /// a fork, and not fetched here.
    Unanswered { at: Instant, absent: bool },
}

impl Containment {
    pub(super) fn due(&self, now: Instant) -> bool {
        matches!(self, Self::Unanswered { at, .. } if now.duration_since(*at) >= UNANSWERED_FOR)
    }

    fn ahead(self) -> Option<u32> {
        match self {
            Self::Answered { ahead, .. } => Some(ahead),
            Self::Unanswered { .. } => None,
        }
    }
}

/// What Git here said about worktrees' commits against pull requests'
/// heads, kept across passes.
#[derive(Debug, Default)]
pub(super) struct Heads {
    /// Answers by (pull request head, worktree head).
    pub(super) contained: BTreeMap<(String, String), Containment>,
    /// Each pull request's newest head that Git here has. A newer head
    /// pushed from elsewhere is not here until fetched, and adds to this
    /// one, so a worktree is compared with this one meanwhile: the pull
    /// request stays its work, and what it has not pushed stays known.
    pub(super) here: BTreeMap<PullRequestKeyOrd, String>,
    /// Each pull request's branch as a remote here last fetched it, read
    /// while its head is not here. A push of the worktree's commits to that
    /// branch from here moves it, so what it holds was pushed.
    pub(super) fetched: BTreeMap<PullRequestKeyOrd, String>,
}

/// A worktree's commit against a pull request's head, as far as Git here
/// can say.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Compared {
    /// Its commits the head lacks, or, while the head is not here, the
    /// newest head that is.
    pub ahead: Option<u32>,
    /// Whether the head has commits it lacks.
    pub behind: Option<bool>,
}

impl Heads {
    pub(super) fn compare(
        &self,
        key: &PullRequestKeyOrd,
        head: &str,
        pull_request_head: &str,
    ) -> Compared {
        if head == pull_request_head {
            return Compared {
                ahead: Some(0),
                behind: Some(false),
            };
        }
        let answer = self
            .contained
            .get(&(pull_request_head.to_owned(), head.to_owned()));
        if let Some(Containment::Answered { ahead, behind }) = answer {
            return Compared {
                ahead: Some(*ahead),
                behind: Some(*behind > 0),
            };
        }
        let absent = matches!(answer, Some(Containment::Unanswered { absent: true, .. }));
        Compared {
            // The fewest of its commits any of them lacks: none, when one
            // holds them all.
            ahead: self
                .standing_in(key, pull_request_head)
                .filter_map(|standing| {
                    if standing == head {
                        Some(0)
                    } else {
                        self.contained
                            .get(&(standing.to_owned(), head.to_owned()))?
                            .ahead()
                    }
                })
                .min(),
            behind: absent.then_some(true),
        }
    }

    /// The pairs Git is asked about for `question`: its own, and, until Git
    /// has answered that, those for the commits standing in for the pull
    /// request's head.
    pub(super) fn pairs(&self, question: &Question<'_>) -> Vec<(String, String)> {
        let pair = question.pair();
        let answered = matches!(
            self.contained.get(&pair),
            Some(Containment::Answered { .. })
        );
        let standing_in = self
            .standing_in(&question.key, question.pull_request_head)
            .filter(|_| !answered)
            .map(|standing| (standing.to_owned(), question.head.to_owned()))
            .collect::<Vec<_>>();
        std::iter::once(pair)
            .chain(standing_in)
            .filter(|(pull_request_head, head)| pull_request_head != head)
            .collect()
    }

    /// What Git is to be asked about for `questions` at `now`, each pair
    /// once, the first to ask last.
    pub(super) fn due(&self, questions: &[Question<'_>], now: Instant) -> Vec<Due> {
        let mut due: BTreeMap<(String, String), Due> = BTreeMap::new();
        for question in questions {
            let own = question.pair();
            for pair in self.pairs(question) {
                if self
                    .contained
                    .get(&pair)
                    .is_some_and(|known| !known.due(now))
                {
                    continue;
                }
                let branch = (pair == own).then(|| question.branch.clone()).flatten();
                let entry = due.entry(pair.clone()).or_insert_with(|| Due {
                    priority: question.priority,
                    pair,
                    path: question.path.to_path_buf(),
                    key: question.key.clone(),
                    branch: None,
                });
                entry.priority = entry.priority.max(question.priority);
                if entry.branch.is_none() {
                    entry.branch = branch;
                }
            }
        }
        let mut due = due.into_values().collect::<Vec<_>>();
        // The user's own pull requests, then those named most recently.
        due.sort_by_key(|due| due.priority);
        due
    }

    /// Keeps Git's `answer` for `asked`, and the tip of its pull request's
    /// branch as `fetched` here when that was read. Returns what to ask
    /// about next because of it: while the pull request's head is not here,
    /// how the worktree compares with what stands in for it.
    pub(super) fn record(
        &mut self,
        asked: &Due,
        answer: Containment,
        fetched: Option<String>,
    ) -> Vec<Due> {
        let (pull_request_head, head) = &asked.pair;
        let mut next = Vec::new();
        match answer {
            Containment::Answered { .. } => {
                self.here
                    .insert(asked.key.clone(), pull_request_head.clone());
                self.fetched.remove(&asked.key);
            }
            Containment::Unanswered { absent: true, .. } => {
                if asked.branch.is_some() {
                    match fetched {
                        Some(tip) => self.fetched.insert(asked.key.clone(), tip),
                        None => self.fetched.remove(&asked.key),
                    };
                }
                next.extend(
                    self.standing_in(&asked.key, pull_request_head)
                        .filter(|standing| standing != head)
                        .map(|standing| (standing.to_owned(), head.clone()))
                        .filter(|pair| !self.contained.contains_key(pair))
                        .map(|pair| Due {
                            priority: u64::MAX,
                            pair,
                            path: asked.path.clone(),
                            key: asked.key.clone(),
                            branch: None,
                        }),
                );
            }
            Containment::Unanswered { .. } => {}
        }
        self.contained.insert(asked.pair.clone(), answer);
        next
    }

    /// Notes each of `questions` whose pull request's head Git here has.
    pub(super) fn note_here(&mut self, questions: &[Question<'_>]) {
        for question in questions {
            if question.head == question.pull_request_head
                || matches!(
                    self.contained.get(&question.pair()),
                    Some(Containment::Answered { .. })
                )
            {
                self.here
                    .insert(question.key.clone(), question.pull_request_head.to_owned());
            }
        }
    }

    /// Keeps only what `questions` ask about.
    pub(super) fn retain(&mut self, questions: &[Question<'_>]) {
        let keys = questions
            .iter()
            .map(|question| &question.key)
            .collect::<BTreeSet<_>>();
        self.here.retain(|key, _| keys.contains(key));
        self.fetched.retain(|key, _| keys.contains(key));
        let pairs = questions
            .iter()
            .flat_map(|question| self.pairs(question))
            .collect::<BTreeSet<_>>();
        self.contained.retain(|pair, _| pairs.contains(pair));
    }

    pub(super) fn is_empty(&self) -> bool {
        self.contained.is_empty() && self.here.is_empty() && self.fetched.is_empty()
    }

    /// The commits here that stand in for `key`'s head at
    /// `pull_request_head` while Git has not answered for it: its newest
    /// earlier head, and its branch as last fetched.
    fn standing_in<'a>(
        &'a self,
        key: &PullRequestKeyOrd,
        pull_request_head: &'a str,
    ) -> impl Iterator<Item = &'a str> + 'a {
        let earlier = self.here.get(key).map(String::as_str);
        let fetched = self
            .fetched
            .get(key)
            .map(String::as_str)
            .filter(move |fetched| Some(*fetched) != earlier);
        earlier
            .into_iter()
            .chain(fetched)
            .filter(move |standing| *standing != pull_request_head)
    }
}

/// A pair Git is to be asked about: (pull request head, worktree head) for
/// the worktree at `path` and `key`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Due {
    pub priority: u64,
    pub pair: (String, String),
    pub path: PathBuf,
    pub key: PullRequestKeyOrd,
    /// The pull request's branch, read when Git does not have its head.
    pub branch: Option<Branch>,
}

/// A pull request's head branch: the repository it is pushed to, and its
/// name there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Branch {
    pub repository: GitHubRepoKey,
    pub name: String,
}

/// What [`ask`] asks Git.
pub(super) trait Git {
    /// How the worktree at `path`, at `head`, compares with
    /// `pull_request_head`.
    fn containment(&mut self, path: &Path, pull_request_head: &str, head: &str) -> Containment;
    /// The tip of `branch` as a remote here last fetched it.
    fn fetched(&mut self, path: &Path, branch: &Branch) -> Option<String>;
}

/// Asks `git` about at most `limit` of `due`, the last first, and has
/// `record` keep each answer; what that brings up is asked about next.
/// Returns whether any is left for another pass.
pub(super) fn ask(
    mut due: Vec<Due>,
    limit: usize,
    git: &mut impl Git,
    mut record: impl FnMut(&Due, Containment, Option<String>) -> Vec<Due>,
) -> bool {
    for _ in 0..limit {
        let Some(asked) = due.pop() else {
            break;
        };
        let answer = git.containment(&asked.path, &asked.pair.0, &asked.pair.1);
        let fetched = match (&answer, &asked.branch) {
            (Containment::Unanswered { absent: true, .. }, Some(branch)) => {
                git.fetched(&asked.path, branch)
            }
            _ => None,
        };
        for next in record(&asked, answer, fetched) {
            due.retain(|queued| queued.pair != next.pair);
            due.push(next);
        }
    }
    !due.is_empty()
}

/// How the worktree's commit compares with the head of `key` at
/// `pull_request_head`. Whether it was pushed is as the board's scan read
/// it for the user's own pull requests, else as Git answered here; `None`
/// until either has said something.
pub(super) fn head_comparison(
    worktree: &crate::host::work::scan::Worktree,
    key: &PullRequestKeyOrd,
    pull_request_head: &str,
    project: &ProjectFacts,
    heads: &Heads,
) -> Option<crate::work::HeadComparison> {
    let head = worktree.head.as_ref()?.oid.as_str();
    let compared = heads.compare(key, head, pull_request_head);
    let scanned = project.local.as_deref().and_then(|local| {
        local
            .ancestry
            .get(&(head.to_owned(), pull_request_head.to_owned()))
    });
    let unpushed = scanned
        .map(|held| !held)
        .or(compared.ahead.map(|ahead| ahead > 0));
    if unpushed.is_none() && compared.behind.is_none() {
        return None;
    }
    Some(crate::work::HeadComparison {
        unpushed: unpushed.unwrap_or(false),
        unpulled: compared.behind.unwrap_or(false),
    })
}

/// One question for Git: how the worktree at `path`, whose head is `head`,
/// compares with `key`'s head at `pull_request_head`.
#[derive(Debug, Clone)]
pub(super) struct Question<'a> {
    pub path: &'a Path,
    pub key: PullRequestKeyOrd,
    pub head: &'a str,
    pub pull_request_head: &'a str,
    pub branch: Option<Branch>,
    /// Which to ask first: the higher, the sooner.
    pub priority: u64,
}

impl Question<'_> {
    pub(super) fn pair(&self) -> (String, String) {
        (self.pull_request_head.to_owned(), self.head.to_owned())
    }
}

/// Everything Git is asked about for `watched`: whether each edited worktree
/// heading no pull request builds on one the conversation named, the most
/// recently named first, and how each heading its own open one compares
/// with it, before those.
pub(super) fn questions<'a>(
    watched: &'a Watched,
    facts: &'a Facts,
    observed: &'a BTreeMap<PullRequestKeyOrd, Observed>,
    branches: &BTreeMap<(RepoKeyOrd, String), BranchLookup>,
) -> Vec<Question<'a>> {
    let mut questions = own_questions(watched, facts, observed, branches);
    questions.extend(
        candidates(watched, facts, observed, branches)
            .iter()
            .map(Candidate::question),
    );
    questions
}

/// One question: whether the worktree at `path`, whose head is `head`
/// `ahead_of_base` commits beyond the default branch, builds on `key`,
/// open with its head at `pull_request_head`.
#[derive(Debug, Clone)]
pub(super) struct Candidate<'a> {
    pub path: &'a Path,
    pub head: &'a str,
    pub ahead_of_base: u32,
    pub edit: Edit,
    pub key: PullRequestKeyOrd,
    pub pull_request_head: &'a str,
    pub branch: Option<Branch>,
    /// When the conversation last named the pull request.
    pub named: u64,
}

impl<'a> Candidate<'a> {
    pub(super) fn question(&self) -> Question<'a> {
        Question {
            path: self.path,
            key: self.key.clone(),
            head: self.head,
            pull_request_head: self.pull_request_head,
            branch: self.branch.clone(),
            priority: self.named,
        }
    }
}

/// Every pairing of a worktree `watched` edited whose branch heads no pull
/// request of its own with an open pull request of the project's repository
/// it named that no other edited worktree's branch heads: a branch stacked on
/// the conversation's own pull request is not that pull request's work.
pub(super) fn candidates<'a>(
    watched: &'a Watched,
    facts: &'a Facts,
    observed: &'a BTreeMap<PullRequestKeyOrd, Observed>,
    branches: &BTreeMap<(RepoKeyOrd, String), BranchLookup>,
) -> Vec<Candidate<'a>> {
    let Some(project) = facts.project.as_ref() else {
        return Vec::new();
    };
    let Some(repository) = project.repository() else {
        return Vec::new();
    };
    let own = RepoKeyOrd::from(repository);
    let elsewhere = numbered_elsewhere(watched, Some(repository), observed);
    let mut named: BTreeMap<PullRequestKeyOrd, (&'a str, Option<Branch>, u64)> = BTreeMap::new();
    for (reference, aggregate) in &watched.references {
        if bare_elsewhere(reference, &elsewhere) {
            continue;
        }
        let Resolved::Key(key) = resolve(reference, facts, branches) else {
            continue;
        };
        if key.repository != own {
            continue;
        }
        let Some(head) = open_head(project, &key, observed) else {
            continue;
        };
        let entry = named
            .entry(key)
            .or_insert_with_key(|key| (head, head_branch(project, key, observed), aggregate.seen));
        entry.2 = entry.2.max(aggregate.seen);
    }
    if named.is_empty() {
        return Vec::new();
    }
    let edited: Vec<_> = edited(watched, project)
        .into_iter()
        .map(|(worktree, edit)| {
            let own = own_pull_request(worktree, facts, project, observed, branches);
            (worktree, edit, own)
        })
        .collect();
    for own in edited.iter().filter_map(|(_, _, own)| own.as_ref()) {
        named.remove(own);
    }
    edited
        .into_iter()
        .filter(|(_, _, own)| own.is_none())
        .filter_map(|(worktree, edit, _)| {
            let head = worktree.head.as_ref()?.oid.as_str();
            let ahead_of_base = worktree.comparison.as_ref()?.ahead;
            // A worktree with nothing beyond the default branch builds on
            // no pull request's own commits.
            (ahead_of_base > 0).then_some((worktree.path.as_path(), head, ahead_of_base, edit))
        })
        .flat_map(|(path, head, ahead_of_base, edit)| {
            named
                .iter()
                .map(move |(key, (pull_request_head, branch, named))| Candidate {
                    path,
                    head,
                    ahead_of_base,
                    edit,
                    key: key.clone(),
                    pull_request_head,
                    branch: branch.clone(),
                    named: *named,
                })
        })
        .collect()
}

/// The pull request each worktree builds on, by its path: of those whose
/// commits beyond the default branch it shares, the nearest, then the one the
/// conversation named last.
pub(super) fn built_on(
    candidates: &[Candidate<'_>],
    heads: &Heads,
) -> BTreeMap<PathBuf, (PullRequestKeyOrd, Edit)> {
    let mut nearest: BTreeMap<&Path, ((u32, std::cmp::Reverse<u64>), &Candidate<'_>)> =
        BTreeMap::new();
    for candidate in candidates {
        let Some(ahead) = heads
            .compare(&candidate.key, candidate.head, candidate.pull_request_head)
            .ahead
        else {
            continue;
        };
        // Fewer of the worktree's commits beyond the pull request's head
        // than beyond the default branch: the two share commits of their
        // own, not only the default branch's.
        if ahead >= candidate.ahead_of_base {
            continue;
        }
        let rank = (ahead, std::cmp::Reverse(candidate.named));
        match nearest.entry(candidate.path) {
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert((rank, candidate));
            }
            std::collections::btree_map::Entry::Occupied(mut entry) => {
                if rank < entry.get().0 {
                    entry.insert((rank, candidate));
                }
            }
        }
    }
    nearest
        .into_iter()
        .map(|(path, (_, candidate))| (path.to_path_buf(), (candidate.key.clone(), candidate.edit)))
        .collect()
}

/// The head of `key` while it is open, as last read.
pub(super) fn open_head<'a>(
    project: &'a ProjectFacts,
    key: &PullRequestKeyOrd,
    observed: &'a BTreeMap<PullRequestKeyOrd, Observed>,
) -> Option<&'a str> {
    let head = match newest(Some(project), key, observed)? {
        Newest::Listed(found) => (found.state.0 == "OPEN").then_some(found.head_ref_oid.as_str()),
        Newest::Observed(_, found) => {
            (found.state == crate::work::PullRequestState::Open).then_some(found.head_oid.as_str())
        }
    }?;
    (!head.is_empty()).then_some(head)
}

/// The branch `key`'s head is pushed to, as last read.
fn head_branch(
    project: &ProjectFacts,
    key: &PullRequestKeyOrd,
    observed: &BTreeMap<PullRequestKeyOrd, Observed>,
) -> Option<Branch> {
    match newest(Some(project), key, observed)? {
        Newest::Listed(found) => Some(Branch {
            repository: found.head_repository_key()?,
            name: found.head_ref_name.clone(),
        }),
        Newest::Observed(observation, _) => observation.head_branch.clone(),
    }
    .filter(|branch| !branch.name.is_empty())
}

/// How each edited worktree whose branch heads an open pull request of its
/// own compares with that pull request's head, asked before any other.
fn own_questions<'a>(
    watched: &'a Watched,
    facts: &'a Facts,
    observed: &'a BTreeMap<PullRequestKeyOrd, Observed>,
    branches: &BTreeMap<(RepoKeyOrd, String), BranchLookup>,
) -> Vec<Question<'a>> {
    let Some(project) = facts.project.as_ref() else {
        return Vec::new();
    };
    edited(watched, project)
        .into_iter()
        .filter_map(|(worktree, _)| {
            let key = own_pull_request(worktree, facts, project, observed, branches)?;
            let pull_request_head = open_head(project, &key, observed)?;
            Some(Question {
                path: worktree.path.as_path(),
                branch: head_branch(project, &key, observed),
                key,
                head: worktree.head.as_ref()?.oid.as_str(),
                pull_request_head,
                priority: u64::MAX,
            })
        })
        .collect()
}

/// The pull request the worktree's branch heads, when edits on it are that
/// pull request's work, which the list shows the worktree on already.
fn own_pull_request(
    worktree: &crate::host::work::scan::Worktree,
    facts: &Facts,
    project: &ProjectFacts,
    observed: &BTreeMap<PullRequestKeyOrd, Observed>,
    branches: &BTreeMap<(RepoKeyOrd, String), BranchLookup>,
) -> Option<PullRequestKeyOrd> {
    let branch = worktree.branch.as_deref()?;
    let reference = Reference::Branch {
        repository: None,
        name: branch.to_owned(),
    };
    match resolve(&reference, facts, branches) {
        Resolved::Key(key) if project.edits_belong_to(&key, branch, observed) != Some(false) => {
            Some(key)
        }
        _ => None,
    }
}
