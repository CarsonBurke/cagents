//! Pull request links in a transcript, shown as what they name.
//!
//! An agent writes `https://github.com/acme/widgets/pull/20` far more often
//! than it says what that pull request is, and a run of such addresses is
//! noise that wraps mid-word. A link that is exactly a pull request's address
//! reads instead as GitHub writes a reference: the pull request's state
//! glyph, `#20` (or `owner/repo#20` from another repository) and its title,
//! shortened to a glance, which wraps only between its title's words. The address itself stays the
//! link's destination and is what Copy gives back. An issue's address reads
//! the same way, with the issue's glyph, or the pull request's where GitHub
//! says its number is one.
//!
//! Labels cost no request of their own. They come from what the window
//! already holds: the pull requests its projects list, which their GitHub
//! polls keep current, and, for the conversation the inspector shows, the
//! daemon's list of the pull requests and issues it names (see
//! [`crate::work::ConversationPullRequests`]). A link to one neither holds
//! reads as its reference alone, without a state glyph.
//!
//! A title rarely changes, but a state does, so a link shows one only while
//! something keeps it current: a project's poll, or the inspector's list while
//! it watches the conversation, that read it recently enough (see
//! [`holds_until`]). A poll or a daemon that fails, pauses or goes away stops
//! confirming it, and the link then keeps its title without a glyph rather
//! than show a state that may since have changed. Merged is final.
//!
//! An agent also names pull requests by number, as `#20` or
//! `acme/tools#20`, the way GitHub's own text does. Such a reference, a whole
//! token in a message's prose, opens a pull request the window knows by that
//! number in the chat's repository, or in the one it names, and shows its
//! state glyph, but keeps its words: the number is part of the author's
//! sentence, as on GitHub, and the title is in its tip. Issues and pull
//! requests share their numbers, so a known pull request is the only thing
//! the reference can mean. One the window does not know stays as written,
//! with no glyph and no link: it may be an issue. A reference in code, or in
//! a link's own words, is the author's literal text, and so is a count: a
//! bare `#1` and `#2`, and the `#3` … that follow them, number the message's
//! own points (see [`Scope::counts`]). Copy gives back the reference as written.
//!
//! A bare `#20` means the chat's repository's only while nothing the agent
//! wrote points elsewhere. Providers say nothing about which repository a
//! number is in, so the evidence is the message's own text (see [`Scope`])
//! and the pull requests the inspector's list says the conversation's tool
//! calls and their output named. Where that points to one other repository,
//! the reference reads as that repository's pull request, named in full; where
//! it points to several, or to one whose pull request the window does not
//! know, it stays as written. No link is better than another pull
//! request's. A message with no such evidence still reads its numbers in the
//! chat's repository, even when the agent meant another.
//!
//! The labels are an input to a chat's Markdown, like the syntax theme. Each
//! prepared message keeps the pull requests it links to and the numbers it
//! mentions, known or not, so a change to the labels prepares again only the
//! messages naming one that now reads otherwise, including a number the
//! window has only now come to know, without reading any message's text.

use crate::github_identity::{GitHubRepoKey, PullRequestKey};
use crate::model::ProjectId;
use crate::pull_request_signals::scope::{
    QUALIFIER_BYTES, Qualifier, qualifier, qualifier_floor, references_within,
};
pub use crate::pull_request_signals::scope::{Reference, Scope};
use crate::sidebar::SidebarProject;
use crate::ui_controls::{Holds, ReferenceKind, ReferenceState, WorktreePullRequestState};
#[cfg(test)]
use crate::work::IssueState;
#[cfg(any(test, feature = "test-support"))]
use crate::work::PullRequestState;
use crate::work::{
    Check, CheckState, ConversationIssue, ConversationPullRequest, ConversationPullRequests,
    DiffStat, Relation, Review,
};
use cosmic::iced;
use std::{
    borrow::Cow,
    collections::{HashMap, HashSet, VecDeque},
    ops::Range,
    sync::{Arc, Weak},
};
use unicode_segmentation::UnicodeSegmentation;

mod card;
pub use card::{
    Card, Checks, FailingCheck, LinkTip, Live, Place, PlaceChannel, PlacePane, Size, Stamp, Status,
};

/// The most of a title a link shows, in characters. About a third of a
/// reading column: enough to tell pull requests apart, short enough that a
/// sentence naming three of them still reads as a sentence.
const TITLE_CHARACTERS: usize = 40;

/// Where a link's state glyph is drawn. Two figure spaces are a little over
/// an em in common faces, the glyph's size and a gap, and unlike an em space
/// they never let a line break between the glyph and the number after it.
pub(crate) const GLYPH_SPACE: &str = "\u{2007}\u{2007}";

/// Joins a reference to its title's first word, so a label never leaves its
/// glyph and number alone at the end of a line. The title's other words wrap
/// as any link's do, which keeps a long label readable in a table cell or a
/// narrow pane rather than broken inside a word.
const NO_BREAK: char = '\u{a0}';

/// Closes a break a label's own characters would allow, as after the slash in
/// `acme/tools` or a hyphen in a title, without taking any room.
pub(crate) const WORD_JOINER: char = '\u{2060}';

/// Until when `state`, last read at `read_at`, is shown as a pull request's
/// or an issue's, by the rule every list of pull requests shares (see
/// [`ReferenceState::holds_until`]).
fn holds_until(state: impl Into<ReferenceState>, read_at: Option<u64>) -> u64 {
    state.into().holds_until(read_at)
}

/// What a link's leading glyph says about what it names: a pull request's
/// state, as every list shows one, or an issue's, or `None` while GitHub has
/// not said or could not be asked.
pub(crate) type Glyph = Option<ReferenceState>;

/// A link's label: its glyph, and the text after it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Label {
    pub glyph: Glyph,
    /// Whether it names a pull request or an issue.
    pub kind: ReferenceKind,
    pub text: String,
    /// The reference and the whole title, which the label may shorten.
    summary: String,
    /// The whole title, when it is known.
    title: Option<String>,
}

impl Label {
    /// What hovering the link says: what it is, in full, then its state in
    /// words, which a small glyph only suggests, and where it goes.
    pub fn tip(&self, destination: &str) -> String {
        let state = self
            .glyph
            .map_or("State unknown", ReferenceState::description);
        format!("{}\n{state} · {destination}", self.summary)
    }
}

/// How one chat's pull request links read: from the pull requests the
/// window's projects already list, and from the inspector's list for the
/// conversation when it has shown one. Nothing here asks GitHub or the daemon
/// for anything; a link to a pull request neither holds reads as its
/// reference alone, without a state glyph.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Labels {
    /// The chat's own repository, whose pull requests are named by number
    /// alone.
    repository: Option<Repository>,
    /// What each of the window's projects lists, shared by every chat.
    board: Arc<[Arc<Facts>]>,
    /// What the inspector last listed for this conversation, which also
    /// holds pull requests no project lists.
    conversation: Arc<Facts>,
    /// Whether the inspector still watches the conversation. Once it stops,
    /// nothing keeps its list current, so of what only that list says, only
    /// a merge still shows.
    watched: bool,
    /// The repositories in which the inspector's list says the conversation
    /// named each number, as its tool calls and their output did with
    /// `gh pr view 339 -R owner/repo` or an address, and the chat's own
    /// repository where the conversation worked on that pull request. A bare
    /// `#339` in the chat may mean any of them.
    numbered: Arc<Numbered>,
    /// The same, from the conversation's tool calls the chat holds, which
    /// say it before the inspector has listed the conversation, or when it
    /// never does.
    tooled: Arc<Numbered>,
    /// What the window holds beyond the labels, for hover cards.
    window: card::Shared,
    /// Where the chat's link tips read these labels' successors.
    live: Live,
}

/// Each number a conversation names a pull request by, with the
/// repositories it names it in.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Numbered(HashMap<u64, Box<[Repository]>>);

impl Numbered {
    fn of_conversation(list: &ConversationPullRequests) -> Self {
        let own = list.repository.as_ref().map(Repository::of);
        let mut numbered = HashMap::<u64, Vec<Repository>>::new();
        for row in &list.pull_requests {
            let repository = Repository::of(&row.repository);
            // The daemon lists a bare `#N` in prose as the chat's own where
            // nothing points elsewhere, so one only mentioned there is what
            // `#N` means by default and says nothing more about it.
            if own.as_ref() == Some(&repository) && !row.relation.worked_on() {
                continue;
            }
            let repositories = numbered.entry(row.number).or_default();
            if !repositories.contains(&repository) {
                repositories.push(repository);
            }
        }
        // An issue is only ever mentioned, so only one in another repository
        // says more of what `#N` means.
        for issue in &list.issues {
            let repository = Repository::of(&issue.repository);
            if own.as_ref() == Some(&repository) {
                continue;
            }
            let repositories = numbered.entry(issue.number).or_default();
            if !repositories.contains(&repository) {
                repositories.push(repository);
            }
        }
        Self(
            numbered
                .into_iter()
                .map(|(number, repositories)| (number, repositories.into()))
                .collect(),
        )
    }

    fn get(&self, number: u64) -> &[Repository] {
        self.0.get(&number).map_or(&[], |repositories| repositories)
    }

    fn name(&mut self, repository: Repository, number: u64) {
        let repositories = self.0.entry(number).or_default();
        if !repositories.contains(&repository) {
            let mut grown = std::mem::take(repositories).into_vec();
            grown.push(repository);
            *repositories = grown.into();
        }
    }
}

/// Recent settled rows to remember across transcript publications. This
/// covers several history pages and is shared by the chat and its agents.
const TOOL_SCAN_CACHE_ROWS: usize = 1024;

/// The pull requests a chat's own tool calls name by repository and number,
/// as `gh pr view 339 -R owner/repo`, a pull request's address in a command,
/// or a forge tool's arguments do: read with the daemon's own reading of a
/// call (see [`crate::pull_request_signals::call`]), so a bare `#339` in the
/// chat means what its tool calls meant before the inspector has listed the
/// conversation. Its agents' calls count, as they do in the daemon's list.
///
/// A call is read once it has settled, and again if its publication changes
/// or it returns after leaving the scan cache. What a call named stays named
/// for the conversation, as it does in the daemon's list, though the chat
/// lets the call itself go.
/// Only the calls the chat has held count: those of a long conversation's
/// earlier turns the chat never loaded wait for the inspector's list. A call
/// on a branch, as a bare `gh pr merge` is, names nothing here: which pull
/// request a branch heads is the forge's to say, and so the inspector's.
#[derive(Debug, Default)]
pub struct Tooled {
    /// The conversation the calls are of.
    conversation: Option<crate::model::TerminalId>,
    /// Addresses of the settled rows in `read_order`.
    read: HashSet<usize>,
    /// Keep scanned allocations weakly in insertion order so their addresses
    /// cannot be reused while cached and their command and output can be freed.
    read_order: VecDeque<Weak<crate::chat::Item>>,
    numbered: Arc<Numbered>,
    /// What of `numbered` the calls worked on rather than only mentioned.
    worked: Numbered,
    /// Numbers the calls worked on without naming a repository, as `gh pr
    /// merge 20` does, which the daemon takes for the chat's own.
    worked_own: HashSet<u64>,
    /// Counts the changes to what the calls name.
    revision: u64,
}

impl Tooled {
    /// Reads what `conversation`'s settled tool calls in `now`, its own and
    /// its agents', name that has not been read, and reports whether what
    /// they name changed. The items each transcript shares with `previous`,
    /// the snapshot observed last, from its start are not looked at again.
    /// Another conversation's calls start afresh.
    pub fn observe(
        &mut self,
        conversation: crate::model::TerminalId,
        previous: &crate::chat::Snapshot,
        now: &crate::chat::Snapshot,
    ) -> bool {
        let fresh = self.conversation != Some(conversation);
        let mut changed = false;
        if fresh {
            changed = !self.numbered.0.is_empty() || !self.worked_own.is_empty();
            *self = Self {
                conversation: Some(conversation),
                revision: self.revision,
                ..Self::default()
            };
        }
        let mut numbered = None;
        changed |= self.read_items(
            if fresh { &[] } else { &previous.items },
            &now.items,
            &mut numbered,
        );
        for agent in &now.subagents {
            let earlier = (!fresh)
                .then(|| {
                    previous
                        .subagents
                        .iter()
                        .find(|earlier| earlier.id == agent.id)
                })
                .flatten()
                .map_or(&[][..], |earlier| &earlier.items);
            changed |= self.read_items(earlier, &agent.items, &mut numbered);
        }
        if let Some(numbered) = numbered {
            self.numbered = Arc::new(numbered);
            changed = true;
        }
        if changed {
            self.revision += 1;
        }
        changed
    }

    /// Reads one transcript's calls, naming what is new in `numbered`, taken
    /// from `self.numbered` once something is. Reports whether work was newly
    /// recorded.
    fn read_items(
        &mut self,
        previous: &[Arc<crate::chat::Item>],
        items: &[Arc<crate::chat::Item>],
        numbered: &mut Option<Numbered>,
    ) -> bool {
        use crate::pull_request_signals::{self, Reference};
        let unchanged = previous
            .iter()
            .zip(items)
            .take_while(|(before, now)| Arc::ptr_eq(before, now))
            .count();
        let mut changed = false;
        for item in &items[unchanged..] {
            let address = Arc::as_ptr(item) as usize;
            if self.read.contains(&address) {
                continue;
            }
            let Some(signals) = pull_request_signals::call(&item.content) else {
                continue;
            };
            if self.read_order.len() == TOOL_SCAN_CACHE_ROWS
                && let Some(old) = self.read_order.pop_front()
            {
                self.read.remove(&(old.as_ptr() as usize));
            }
            self.read.insert(address);
            self.read_order.push_back(Arc::downgrade(item));
            for signal in signals {
                let worked = signal.relation.worked_on();
                let (repository, number) = match signal.reference {
                    Reference::PullRequest(key) | Reference::Issue(key) => (
                        Repository::of(&GitHubRepoKey::from(&key.repository)),
                        key.number,
                    ),
                    Reference::Number(number) => {
                        changed |= worked && self.worked_own.insert(number);
                        continue;
                    }
                    Reference::Branch { .. }
                    | Reference::CurrentBranch { .. }
                    | Reference::Bare { .. } => continue,
                };
                if worked && !self.worked.get(number).contains(&repository) {
                    // Work counts in the chat's own repository, where a
                    // mention does not.
                    self.worked.name(repository.clone(), number);
                    changed = true;
                }
                let current = numbered.as_ref().unwrap_or(&self.numbered);
                if current.get(number).contains(&repository) {
                    continue;
                }
                numbered
                    .get_or_insert_with(|| Numbered(self.numbered.0.clone()))
                    .name(repository, number);
            }
        }
        changed
    }

    /// Counts the changes to what the calls name, so the labels built from
    /// them can tell they are stale.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// What the calls name for a chat of `own` repository. A pull request
    /// of its own the calls only mentioned says nothing of what `#N` means,
    /// which is the chat's own by default, as one the inspector lists only
    /// as mentioned does not; one they worked on by number alone is its own.
    fn numbered(&self, own: Option<&Repository>) -> Arc<Numbered> {
        let Some(own) = own else {
            return self.numbered.clone();
        };
        let kept = |number: u64, repository: &Repository| {
            repository != own || self.worked.get(number).contains(repository)
        };
        let as_is = self.numbered.0.iter().all(|(number, repositories)| {
            repositories
                .iter()
                .all(|repository| kept(*number, repository))
        }) && self
            .worked_own
            .iter()
            .all(|number| self.numbered.get(*number).contains(own));
        if as_is {
            return self.numbered.clone();
        }
        let mut numbered = Numbered(
            self.numbered
                .0
                .iter()
                .filter_map(|(number, repositories)| {
                    let kept: Box<[Repository]> = repositories
                        .iter()
                        .filter(|repository| kept(*number, repository))
                        .cloned()
                        .collect();
                    (!kept.is_empty()).then_some((*number, kept))
                })
                .collect(),
        );
        for number in &self.worked_own {
            numbered.name(own.clone(), *number);
        }
        Arc::new(numbered)
    }
}

/// What a link reads of the pull request it names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Known<'a> {
    title: &'a str,
    glyph: Glyph,
    kind: ReferenceKind,
    /// Where a reference by number opens.
    address: &'a str,
}

/// What is known of pull requests, by repository and number.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Facts(HashMap<Id, Fact>);

impl Facts {
    /// What a conversation's list from the daemon says of its pull requests
    /// at `now`.
    pub(crate) fn of_conversation(list: &ConversationPullRequests, now: u64) -> Self {
        let issues = list.issues.iter().map(|issue| {
            (
                Id {
                    repository: Repository::of(&issue.repository),
                    number: issue.number,
                },
                Fact::of_issue(issue, now),
            )
        });
        Self(
            list.pull_requests
                .iter()
                .filter_map(|row| {
                    let link = ConversationLink::of(row);
                    let fact = link.fact?;
                    Some((
                        Id {
                            repository: Repository::of(link.repository),
                            number: link.number,
                        },
                        fact.display(link.relation, conversation_read_at(row), now),
                    ))
                })
                // A number is a pull request or an issue, never both; a pull
                // request the daemon read wins over an issue it misread.
                .chain(issues)
                .fold(HashMap::new(), |mut facts, (id, fact)| {
                    facts.entry(id).or_insert(fact);
                    facts
                }),
        )
    }

    /// What a project lists, each pull request by its address, with the
    /// states that still hold.
    fn of_project(project: &SidebarProject, holds: Holds) -> Self {
        Self(
            project
                .display_pull_requests()
                .iter()
                .filter_map(|row| {
                    let key = PullRequestKey::from_url(row.url.as_str()).ok()?;
                    Some((
                        Id::of(&key),
                        Fact {
                            title: displayable(&row.title),
                            glyph: row
                                .state
                                .filter(|state| holds.shows(*state))
                                .map(ReferenceState::PullRequest),
                            kind: ReferenceKind::PullRequest,
                            address: Arc::from(row.url.as_str()),
                            details: card::Details::of_project(row),
                        },
                    ))
                })
                .collect(),
        )
    }

    fn get(&self, id: &Id) -> Option<&Fact> {
        self.0.get(id)
    }
}

/// What the conversation says of a link, apart from when it last confirmed it.
/// Borrow strings so comparing remembered rows needs no rendered labels or cards.
struct ConversationLink<'a> {
    repository: &'a GitHubRepoKey,
    number: u64,
    relation: Relation,
    fact: Option<ConversationFact<'a>>,
}

#[derive(PartialEq, Eq)]
struct ConversationFact<'a> {
    title: &'a str,
    address: &'a str,
    state: WorktreePullRequestState,
    updated_at: &'a str,
    counts: Option<crate::work::Checks>,
    failing: Option<(&'a str, Option<&'a str>)>,
    review: Option<Review>,
    diff: Option<DiffStat>,
}

impl<'a> ConversationLink<'a> {
    fn of(row: &'a ConversationPullRequest) -> Self {
        Self {
            repository: &row.repository,
            number: row.number,
            relation: row.relation,
            fact: row
                .pull_request
                .as_ref()
                .map(|pull_request| ConversationFact {
                    title: &pull_request.title,
                    address: &pull_request.url,
                    state: WorktreePullRequestState::from_work(pull_request),
                    updated_at: &pull_request.updated_at,
                    counts: pull_request
                        .checks
                        .filter(|counts| counts.outcome().is_some()),
                    failing: named_failing_check(row).map(|check| {
                        (
                            check.name.as_str(),
                            Some(check.url.as_str()).filter(|url| !url.is_empty()),
                        )
                    }),
                    review: pull_request.review,
                    diff: row.diff,
                }),
        }
    }
}

impl ConversationFact<'_> {
    fn display(self, relation: Relation, read_at: Option<u64>, now: u64) -> Fact {
        Fact {
            title: displayable(self.title),
            address: Arc::from(self.address),
            glyph: (holds_until(self.state, read_at) > now)
                .then_some(ReferenceState::PullRequest(self.state)),
            kind: ReferenceKind::PullRequest,
            details: card::Details {
                updated_at: card::timestamp(self.updated_at),
                checks: self.counts.map(|counts| Checks::Counted {
                    counts,
                    failing: self.failing.map(|(name, url)| FailingCheck {
                        name: name.into(),
                        url: url.map(str::to_owned),
                    }),
                }),
                review: self.review,
                size: self.diff.map(|diff| Size {
                    additions: diff.additions,
                    deletions: diff.deletions,
                    files: None,
                }),
                relation: Some(relation).filter(|relation| relation.worked_on()),
                read_at,
                ..Default::default()
            },
        }
    }
}

/// Whether `listed` would change the remembered label or hover card.
/// An unread row keeps the last facts known about it.
pub fn same_conversation_link(
    held: &ConversationPullRequest,
    listed: &ConversationPullRequest,
) -> bool {
    let held = ConversationLink::of(held);
    let listed = ConversationLink::of(listed);
    held.repository == listed.repository
        && held.number == listed.number
        && held.relation == listed.relation
        && (listed.fact.is_none() || held.fact == listed.fact)
}

/// The only individual check shown in a conversation's hover card.
pub fn named_failing_check(row: &ConversationPullRequest) -> Option<&Check> {
    if row.pull_request.as_ref()?.checks?.failed != 1 {
        return None;
    }
    row.checks
        .iter()
        .find(|check| check.state == CheckState::Failed)
}

/// The state a conversation's list gives a pull request, and until when.
fn listed_state(row: &ConversationPullRequest) -> Option<(WorktreePullRequestState, u64)> {
    let pull_request = row.pull_request.as_ref()?;
    let state = WorktreePullRequestState::from_work(pull_request);
    Some((state, holds_until(state, conversation_read_at(row))))
}

/// When a conversation's list last confirmed what it says of `row`.
pub fn conversation_read_at(row: &ConversationPullRequest) -> Option<u64> {
    let pull_request = row.pull_request.as_ref()?;
    // A listing GitHub says is unchanged is confirmed later than it was read.
    (pull_request.read.map(|read| read.at_unix_ms)).max(row.observed_at_unix_ms)
}

/// The window's index of what its projects list of pull requests, which every
/// chat labels its links from. A project's part is rebuilt only when its list
/// or repository changes, which comparing a revision per project detects, so
/// one project's poll reads none of the others' pull requests.
#[derive(Debug, Default)]
pub struct Board {
    projects: Vec<Listed>,
    /// Each project's facts in sidebar order, shared by every chat's labels.
    facts: Arc<[Arc<Facts>]>,
    /// Each project's repository, in the same order, as the labels last read.
    repositories: Vec<(ProjectId, Option<Repository>)>,
    generation: u64,
    /// When time alone next changes what the index says.
    lapses_at: Option<u64>,
    /// When each project was last polled, as the window's cards were told.
    polled: Vec<(ProjectId, Option<u64>)>,
    /// Where the projects have each pull request checked out.
    work: card::WorkIndex,
    /// What the window holds beyond the labels, shared by every chat's.
    window: card::Shared,
}

/// What one project lists, and what it was built from.
#[derive(Debug)]
struct Listed {
    project: ProjectId,
    revision: u64,
    key: Option<GitHubRepoKey>,
    repository: Option<Repository>,
    holds: Holds,
    facts: Arc<Facts>,
}

impl Board {
    /// Rebuilds the part of the index for each project whose pull requests or
    /// repository changed since it was built, or whose states no longer hold
    /// at `now` given when its poll last succeeded, and reports whether
    /// anything the index says did.
    pub fn refresh<'a>(
        &mut self,
        projects: &[SidebarProject],
        repository: impl Fn(ProjectId) -> Option<&'a GitHubRepoKey>,
        polled_at: impl Fn(ProjectId) -> Option<u64>,
        now: u64,
    ) -> bool {
        let holds = |project| Holds::at(now, polled_at(project));
        self.observe_polls(projects, &repository, &polled_at);
        self.lapses_at = projects
            .iter()
            .filter_map(|project| Holds::next_lapse(now, polled_at(project.id)))
            .min();
        let current = |listed: &Listed, project: &SidebarProject| {
            listed.project == project.id
                && listed.holds == holds(project.id)
                && listed.revision == project.pull_requests_revision()
                && listed.key.as_ref() == repository(project.id)
        };
        if self.projects.len() == projects.len()
            && self
                .projects
                .iter()
                .zip(projects)
                .all(|(listed, project)| current(listed, project))
        {
            return false;
        }
        let mut previous = std::mem::take(&mut self.projects)
            .into_iter()
            .map(|listed| (listed.project, listed))
            .collect::<HashMap<_, _>>();
        self.projects = projects
            .iter()
            .map(|project| {
                let old = match previous.remove(&project.id) {
                    Some(old) if current(&old, project) => return old,
                    old => old,
                };
                let key = repository(project.id).cloned();
                let holds = holds(project.id);
                let facts = Facts::of_project(project, holds);
                Listed {
                    project: project.id,
                    revision: project.pull_requests_revision(),
                    repository: key.as_ref().map(Repository::of),
                    key,
                    holds,
                    facts: match old {
                        Some(old) if *old.facts == facts => old.facts,
                        _ => Arc::new(facts),
                    },
                }
            })
            .collect();
        let reads_alike = self.facts.len() == self.projects.len()
            && self.repositories.len() == self.projects.len()
            && self
                .projects
                .iter()
                .zip(self.facts.iter().zip(&self.repositories))
                .all(|(listed, (facts, (project, repository)))| {
                    Arc::ptr_eq(facts, &listed.facts)
                        && *project == listed.project
                        && *repository == listed.repository
                });
        if reads_alike {
            return false;
        }
        self.facts = self
            .projects
            .iter()
            .map(|listed| listed.facts.clone())
            .collect();
        self.repositories = self
            .projects
            .iter()
            .map(|listed| (listed.project, listed.repository.clone()))
            .collect();
        self.generation += 1;
        true
    }

    /// Tells the window's cards when each repository was last polled, when
    /// any project's poll moved.
    fn observe_polls<'a>(
        &mut self,
        projects: &[SidebarProject],
        repository: &impl Fn(ProjectId) -> Option<&'a GitHubRepoKey>,
        polled_at: &impl Fn(ProjectId) -> Option<u64>,
    ) {
        let unchanged = self.polled.len() == projects.len()
            && projects
                .iter()
                .zip(&self.polled)
                .all(|(project, (id, at))| project.id == *id && polled_at(project.id) == *at);
        if unchanged {
            return;
        }
        self.polled = projects
            .iter()
            .map(|project| (project.id, polled_at(project.id)))
            .collect();
        self.window.polled(
            projects
                .iter()
                .filter_map(|project| {
                    Some((
                        Repository::of(repository(project.id)?),
                        polled_at(project.id)?,
                    ))
                })
                .collect(),
        );
    }

    /// Indexes where `projects` have each pull request checked out, for the
    /// window's cards, when the projects changed since it last looked. Their
    /// channels' and panes' states change far more often than their pull
    /// requests, and change no label, so this is apart from [`Self::refresh`].
    pub fn observe_work(
        &mut self,
        projects: &crate::sidebar::SharedRevisioned<Vec<SidebarProject>>,
    ) {
        self.work.observe(projects, &self.window);
    }

    /// Counts the rebuilds that changed what the index says.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// When time alone next changes what the index says, as of the last
    /// refresh.
    pub fn lapses_at(&self) -> Option<u64> {
        self.lapses_at
    }

    /// The labels for a chat in `project`, with what the inspector listed for
    /// its conversation, whose states hold only while `watched`.
    pub fn labels(
        &self,
        project: Option<ProjectId>,
        inspected: &Inspected,
        tooled: &Tooled,
        watched: bool,
    ) -> Labels {
        let repository = project
            .and_then(|project| {
                self.repositories
                    .iter()
                    .find(|(listed, _)| *listed == project)
            })
            .and_then(|(_, repository)| repository.clone())
            .or_else(|| inspected.repository.clone());
        Labels {
            tooled: tooled.numbered(repository.as_ref()),
            repository,
            board: self.facts.clone(),
            conversation: inspected.facts.clone(),
            watched,
            numbered: inspected.numbered.clone(),
            window: self.window.clone(),
            live: Live::default(),
        }
    }
}

/// What the inspector last listed for one chat's conversation. It stays when the inspector moves to another conversation:
/// it is what was last true, as the inspector keeps a list it lost.
#[derive(Debug, Default)]
pub struct Inspected {
    /// The conversation the list is of.
    conversation: Option<crate::model::TerminalId>,
    /// The list taken, so taking it again costs nothing.
    list: Option<Arc<ConversationPullRequests>>,
    repository: Option<Repository>,
    facts: Arc<Facts>,
    /// When time alone next changes `facts`.
    lapses_at: Option<u64>,
    numbered: Arc<Numbered>,
}

impl Inspected {
    /// The conversation the list taken is of, if any.
    pub fn conversation(&self) -> Option<crate::model::TerminalId> {
        self.conversation
    }

    /// The list taken, if any.
    pub fn list(&self) -> Option<&Arc<ConversationPullRequests>> {
        self.list.as_ref()
    }

    /// Takes the list the inspector holds for `conversation`, which keeps
    /// their order, and reports whether what it says of the links changed.
    /// One of another conversation replaces whatever was taken.
    pub fn accept(
        &mut self,
        conversation: crate::model::TerminalId,
        list: &Arc<ConversationPullRequests>,
        now: u64,
    ) -> bool {
        let another = self.conversation != Some(conversation);
        if another {
            *self = Self {
                conversation: Some(conversation),
                ..Self::default()
            };
        } else if self
            .list
            .as_ref()
            .is_some_and(|taken| Arc::ptr_eq(taken, list))
        {
            return false;
        }
        self.list = Some(list.clone());
        let repository = list.repository.as_ref().map(Repository::of);
        let facts = Facts::of_conversation(list, now);
        self.lapses_at = lapses_at(list, now);
        let numbered = Numbered::of_conversation(list);
        if !another
            && self.repository == repository
            && *self.facts == facts
            && *self.numbered == numbered
        {
            return false;
        }
        self.repository = repository;
        self.facts = Arc::new(facts);
        self.numbered = Arc::new(numbered);
        true
    }

    /// When the next state the list holds stops showing.
    pub fn lapses_at(&self) -> Option<u64> {
        self.lapses_at
    }

    /// Drops the states that no longer hold at `now`.
    pub fn lapse(&mut self, now: u64) {
        if self.lapses_at.is_none_or(|at| at > now) {
            return;
        }
        let Some(list) = &self.list else {
            return;
        };
        self.facts = Arc::new(Facts::of_conversation(list, now));
        self.lapses_at = lapses_at(list, now);
    }
}

/// When the first state `list` still shows at `now` stops showing.
fn lapses_at(list: &ConversationPullRequests, now: u64) -> Option<u64> {
    let issues = list.issues.iter().map(|issue| {
        holds_until(
            ReferenceState::Issue(issue.state),
            issue.observed_at_unix_ms,
        )
    });
    list.pull_requests
        .iter()
        .filter_map(listed_state)
        .map(|(_, until)| until)
        .chain(issues)
        .filter(|&until| until > now && until < u64::MAX)
        .min()
}

/// A repository as GitHub compares one: owner and name ignore case.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Repository {
    host: String,
    port: Option<u16>,
    owner: String,
    name: String,
}

impl Repository {
    fn of(key: &GitHubRepoKey) -> Self {
        Self {
            host: key.host.to_ascii_lowercase(),
            port: key.port,
            owner: key.owner.to_lowercase(),
            name: key.name.to_lowercase(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Id {
    repository: Repository,
    number: u64,
}

impl Id {
    fn of(key: &PullRequestKey) -> Self {
        Self {
            repository: Repository::of(&key.repository),
            number: key.number,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Fact {
    title: String,
    glyph: Glyph,
    kind: ReferenceKind,
    /// Where the pull request is, which a reference by number opens.
    address: Arc<str>,
    /// What else the source says, for the pull request's hover card. A
    /// label reads none of it.
    details: card::Details,
}

impl Fact {
    /// What the conversation's list says of `issue` at `now`.
    fn of_issue(issue: &ConversationIssue, now: u64) -> Self {
        let state = ReferenceState::Issue(issue.state);
        let read_at = issue.observed_at_unix_ms;
        Self {
            title: displayable(&issue.title),
            glyph: (holds_until(state, read_at) > now).then_some(state),
            kind: ReferenceKind::Issue,
            address: Arc::from(issue.url.as_str()),
            details: card::Details {
                author: issue.author.clone(),
                updated_at: card::timestamp(&issue.updated_at),
                read_at,
                ..Default::default()
            },
        }
    }
}

impl Labels {
    /// What is known of `id`: what a project lists, before what the inspector
    /// last listed, and the state of the first that still knows one, or
    /// merged when any says so.
    fn fact(&self, id: &Id) -> Option<Known<'_>> {
        let listed = self.board.iter().filter_map(|facts| facts.get(id));
        let conversation = self.conversation.get(id);
        let first = listed.clone().chain(conversation).next()?;
        let merged = |state: &ReferenceState| state.is_final();
        let mut states = listed.filter_map(|fact| fact.glyph).chain(
            conversation
                .and_then(|fact| fact.glyph)
                .filter(|state| self.watched || merged(state)),
        );
        // A merge is final, so no read that missed it outranks one that saw it.
        let glyph = states.clone().find(merged).or_else(|| states.next());
        Some(Known {
            title: &first.title,
            glyph,
            kind: first.kind,
            address: &first.address,
        })
    }

    /// Whether what a message names reads the same under `other` as under
    /// these labels, without building either label.
    pub fn reads_alike(&self, other: &Self, named: &Named) -> bool {
        match named {
            Named::Link(key) => {
                let id = Id::of(key);
                self.on_github(&id.repository) == other.on_github(&id.repository)
                    && self.id_reads_alike(other, &id)
            }
            Named::Reference(reference) => {
                // A bare number may mean what the conversation named it in.
                // What the message names it in, it names as well (see
                // [`named`]), so that reads alike apart.
                if reference.repository.is_none() {
                    let number = reference.number;
                    let elsewhere = self.elsewhere(number);
                    if elsewhere != other.elsewhere(number)
                        || !elsewhere.iter().all(|repository| {
                            self.id_reads_alike(
                                other,
                                &Id {
                                    repository: repository.clone(),
                                    number,
                                },
                            )
                        })
                    {
                        return false;
                    }
                }
                // Labels of one chat almost always share its repository, so
                // the reference means the same pull request under both.
                if self.repository == other.repository {
                    return self
                        .id(reference)
                        .is_none_or(|id| self.id_reads_alike(other, &id));
                }
                let (mine, theirs) = (self.id(reference), other.id(reference));
                if mine != theirs {
                    // Another repository is meant: alike only while neither
                    // knows the pull request, so both leave it as written.
                    let known = |labels: &Self, id: Option<Id>| {
                        id.is_some_and(|id| labels.fact(&id).is_some())
                    };
                    return !known(self, mine) && !known(other, theirs);
                }
                mine.is_none_or(|id| self.id_reads_alike(other, &id))
            }
        }
    }

    /// Whether the pull request `id` reads the same under `other` as under
    /// these labels: the same reference, title, state and address.
    fn id_reads_alike(&self, other: &Self, id: &Id) -> bool {
        if (self.repository.as_ref() == Some(&id.repository))
            != (other.repository.as_ref() == Some(&id.repository))
        {
            return false;
        }
        if self.board.len() != other.board.len() {
            return self.fact(id) == other.fact(id);
        }
        // Labels after a poll share every source but the polled project's, and
        // a shared source settles a link it holds with one look. The
        // inspector's list reads alike only while both agree it is watched.
        let shared_conversation = self.watched == other.watched;
        let theirs = other.board.iter().chain([&other.conversation]);
        let sources = self.board.iter().chain([&self.conversation]).zip(theirs);
        for (index, (mine, theirs)) in sources.enumerate() {
            let watched_alike = index < self.board.len() || shared_conversation;
            if watched_alike && Arc::ptr_eq(mine, theirs) {
                // Short of a merge, a source after can still change the state.
                if mine
                    .get(id)
                    .is_some_and(|fact| fact.glyph.is_some_and(ReferenceState::is_final))
                {
                    return true;
                }
            } else if mine.get(id).is_some() || theirs.get(id).is_some() {
                return self.fact(id) == other.fact(id);
            }
        }
        true
    }

    /// The repositories the conversation named pull request `number` in:
    /// what the inspector listed, and what the chat's tool calls named.
    fn elsewhere(&self, number: u64) -> std::borrow::Cow<'_, [Repository]> {
        let (listed, tooled) = (self.numbered.get(number), self.tooled.get(number));
        if tooled.iter().all(|repository| listed.contains(repository)) {
            return listed.into();
        }
        let mut both = listed.to_vec();
        both.extend(
            tooled
                .iter()
                .filter(|repository| !listed.contains(repository))
                .cloned(),
        );
        both.into()
    }

    /// Whether `repository` is on a host GitHub answers for: github.com, or
    /// the chat's own repository's, as a GitHub Enterprise one is.
    fn on_github(&self, repository: &Repository) -> bool {
        (repository.host == "github.com" && repository.port.is_none())
            || self
                .repository
                .as_ref()
                .is_some_and(|own| own.host == repository.host && own.port == repository.port)
    }

    /// What a link to `destination` names, as [`addressed`] reads it, where
    /// it reads as that: a pull request's address on any host, and an
    /// issue's on one GitHub answers for or that a source knows. Gitea,
    /// Forgejo and others write an issue's address the same way, and such a
    /// link keeps it rather than read as a GitHub reference.
    pub(crate) fn link(&self, destination: &str) -> Option<(PullRequestKey, ReferenceKind)> {
        let (key, kind) = addressed(destination)?;
        let id = Id::of(&key);
        (kind == ReferenceKind::PullRequest
            || self.on_github(&id.repository)
            || self.fact(&id).is_some())
        .then_some((key, kind))
    }

    /// Whether no source lists any pull request, so no reference by number
    /// can read as one.
    pub(crate) fn knows_none(&self) -> bool {
        self.conversation.0.is_empty() && self.board.iter().all(|facts| facts.0.is_empty())
    }

    /// The pull request `reference` means here: its number in the repository
    /// it names, on the chat's repository's host, or in the chat's own
    /// repository. `None` while a bare number has no repository to be in.
    fn id(&self, reference: &Reference) -> Option<Id> {
        let repository = match &reference.repository {
            None => self.repository.clone()?,
            Some((owner, name)) => {
                let (host, port) = self
                    .repository
                    .as_ref()
                    .map_or(("github.com".to_owned(), None), |repository| {
                        (repository.host.clone(), repository.port)
                    });
                Repository {
                    host,
                    port,
                    owner: owner.to_string(),
                    name: name.to_string(),
                }
            }
        };
        Some(Id {
            repository,
            number: reference.number,
        })
    }

    /// The pull request `reference` means in a message of `scope`. A
    /// reference that names its repository means it there. A bare `#N` the
    /// message counts its points with means none. Any other bare `#N`
    /// means the chat's repository's unless what the agent wrote points
    /// elsewhere: the message, then the conversation, naming that number in
    /// one repository, which is then meant, or in several, when none can be
    /// told. The conversation names it where its tool calls or their output
    /// did, and in the chat's own repository where it worked on that pull
    /// request. A message that names numbers in, or runs `gh`
    /// against, other repositories but not this number leaves it ambiguous.
    /// `None` leaves the reference as written, which is better than another
    /// pull request.
    fn meant(&self, reference: &Reference, scope: &Scope) -> Option<Id> {
        if reference.repository.is_some() {
            return self.id(reference);
        }
        let number = reference.number;
        if scope.counts(number) {
            return None;
        }
        let qualified = |repository: &Qualifier| {
            self.id(&Reference {
                repository: Some(repository.clone()),
                number,
            })
        };
        // One repository is meant, or none can be told.
        let one = |mut ids: Vec<Id>| {
            let first = ids.pop()?;
            ids.iter().all(|id| *id == first).then_some(first)
        };
        let named = scope
            .numbering(number)
            .filter_map(qualified)
            .collect::<Vec<_>>();
        if !named.is_empty() {
            return one(named);
        }
        let conversation = self.elsewhere(number);
        // A repository the message points at, other than the chat's, in
        // which the conversation never named this number, leaves it
        // ambiguous whatever the conversation named.
        let unexplained = scope.repositories.iter().filter_map(qualified).any(|id| {
            self.repository.as_ref() != Some(&id.repository)
                && !conversation.contains(&id.repository)
        });
        if unexplained {
            return None;
        }
        if !conversation.is_empty() {
            return one(conversation
                .iter()
                .map(|repository| Id {
                    repository: repository.clone(),
                    number,
                })
                .collect());
        }
        self.id(reference)
    }

    /// The pull request `reference` names in a message of `scope`, and its
    /// address, when the window knows it; otherwise the reference stays as
    /// written.
    pub(crate) fn resolve(
        &self,
        reference: &Reference,
        scope: &Scope,
    ) -> Option<(PullRequestKey, Arc<str>)> {
        let id = self.meant(reference, scope)?;
        let address = self.fact(&id)?.address;
        let (key, _) = addressed(address).filter(|(key, _)| Id::of(key) == id)?;
        Some((key, Arc::from(address)))
    }

    /// What hovering a link to `key`, labelled `label` and going to
    /// `destination`, opens.
    pub(crate) fn link_tip(
        &self,
        key: PullRequestKey,
        label: &Label,
        destination: &str,
    ) -> Arc<LinkTip> {
        Arc::new(LinkTip::new(key, destination, label, self))
    }

    /// How a link to `key`, at the address of a `kind`, reads: `#20 Retry
    /// stalled daemon handshakes`, or `acme/tools#20 …` from another
    /// repository, or the reference alone while its title is unknown. What a
    /// source knows by that number says what it is; until one does, the
    /// address does.
    pub fn label(&self, key: &PullRequestKey, kind: ReferenceKind) -> Label {
        self.label_for(key, None, kind)
    }

    /// Keep the written reference and show its title in the tip. Add the
    /// repository name when a bare reference resolves outside the chat's.
    /// Only a reference a source knows is resolved, so it says what it is.
    pub(crate) fn reference_label(&self, key: &PullRequestKey, written: &str) -> Label {
        self.label_for(key, Some(written), ReferenceKind::PullRequest)
    }

    fn reference_text<'a>(&self, key: &PullRequestKey, written: &'a str) -> Cow<'a, str> {
        if written.starts_with('#') && self.repository.as_ref() != Some(&Id::of(key).repository) {
            Cow::Owned(qualified_number(key))
        } else {
            Cow::Borrowed(written)
        }
    }

    fn label_for(
        &self,
        key: &PullRequestKey,
        reference: Option<&str>,
        addressed: ReferenceKind,
    ) -> Label {
        let id = Id::of(key);
        let number = if self.repository.as_ref() == Some(&id.repository) {
            format!("#{}", key.number)
        } else {
            qualified_number(key)
        };
        let fact = self.fact(&id);
        let mut text = reference
            .filter(|written| !written.starts_with('#'))
            .unwrap_or(&number)
            .to_owned();
        let mut summary = number;
        if let Some(title) = fact.map(|fact| fact.title.split_whitespace().collect::<Vec<_>>())
            && !title.is_empty()
        {
            summary.push(' ');
            summary.push_str(&title.join(" "));
        }
        let mut rest = String::new();
        if let Some(title) = fact
            .filter(|_| reference.is_none())
            .map(|fact| shortened(fact.title, TITLE_CHARACTERS))
            .filter(|title| !title.is_empty())
        {
            let (first, others) = title.split_once(' ').unwrap_or((&title, ""));
            text.push(NO_BREAK);
            text.push_str(first);
            if !others.is_empty() {
                rest.push(' ');
                rest.push_str(others);
            }
        }
        Label {
            glyph: fact.and_then(|fact| fact.glyph),
            kind: fact.map_or(addressed, |fact| fact.kind),
            text: unbroken(&text) + &rest,
            summary,
            title: fact
                .map(|fact| fact.title.split_whitespace().collect::<Vec<_>>().join(" "))
                .filter(|title| !title.is_empty()),
        }
    }
}

fn qualified_number(key: &PullRequestKey) -> String {
    format!(
        "{}/{}#{}",
        key.repository.owner, key.repository.name, key.number
    )
}

/// `text` with a [`WORD_JOINER`] wherever a line could otherwise break inside
/// it, by the same rules the text layout wraps with, so a label always moves
/// to the next line whole.
fn unbroken(text: &str) -> String {
    let mut joined = String::with_capacity(text.len());
    let mut from = 0;
    for (at, _) in unicode_linebreak::linebreaks(text) {
        if at == text.len() {
            break;
        }
        joined.push_str(&text[from..at]);
        joined.push(WORD_JOINER);
        from = at;
    }
    joined.push_str(&text[from..]);
    joined
}

/// `title` without the characters that would act on the sentence around it
/// rather than show: controls, and bidirectional overrides and isolates that
/// could reorder the agent's words.
fn displayable(title: &str) -> String {
    title
        .chars()
        .filter(|&ch| {
            // Line breaks and tabs still separate words.
            (!ch.is_control() || ch.is_whitespace())
                && !matches!(ch, '\u{61c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
        .collect()
}

/// The repository and number a link names, when its destination is exactly
/// a pull request's or an issue's address, and which of the two the address
/// says it is. GitHub shares numbers between them and sends an issue's
/// address on to the pull request of its number, so what a source knows by
/// that number decides how the link reads. A link into one, such as its files
/// or a comment, keeps its address: shortening it would hide where it goes.
fn addressed(destination: &str) -> Option<(PullRequestKey, ReferenceKind)> {
    // The cheap tests keep every other link off the URL parser.
    let pull_request = || PullRequestKey::from_url(destination).ok();
    let issue = || PullRequestKey::from_issue_url(destination).ok();
    destination
        .contains("/pull/")
        .then(pull_request)
        .flatten()
        .map(|key| (key, ReferenceKind::PullRequest))
        .or_else(|| {
            destination
                .contains("/issues/")
                .then(issue)
                .flatten()
                .map(|key| (key, ReferenceKind::Issue))
        })
}

/// Whether `key` and `other` are one pull request.
pub(crate) fn same(key: &PullRequestKey, other: &PullRequestKey) -> bool {
    Id::of(key) == Id::of(other)
}

/// Where `following`, the text straight after a pull request's label, names
/// it again in brackets, as in `#20 (https://…/pull/20)`: where that name
/// starts and where the closing bracket ends. `space` is what may part the two.
/// `named` is given where a name
/// would start and answers its length, when one does.
///
/// The author wrote both so that either would work as a link; as two labels
/// they read as the same title twice. Only brackets on the same line say so:
/// after a colon or a space, the address can be what the sentence is about.
pub(crate) fn echo(
    following: &str,
    space: &[char],
    named: impl Fn(usize) -> Option<usize>,
) -> Option<(usize, usize)> {
    let at = following.len() - following.strip_prefix(space).unwrap_or(following).len();
    following[at..].strip_prefix('(')?;
    let target = at + 1;
    let end = target + named(target)?;
    following[end..]
        .starts_with(')')
        .then_some((target, end + 1))
}

/// [`echo`] over markdown source, as Find reads it: where `key` named again
/// straight after `at` ends.
fn source_echo(
    text: &str,
    at: usize,
    key: &PullRequestKey,
    labels: &Labels,
    scope: &Scope,
) -> Option<usize> {
    let following = &text[at..];
    // A line wrapped in the source is shown as a space.
    let (_, length) = echo(following, &[' ', '\n'], |target| {
        let rest = &following[target..];
        let bare = rest.strip_prefix('<').unwrap_or(rest);
        if bare.starts_with("https://") {
            let end = bare
                .find(|ch: char| {
                    ch.is_whitespace()
                        || matches!(ch, '"' | '\'' | '<' | '>' | '`' | ')' | ']' | '|')
                })
                .unwrap_or(bare.len());
            let address = bare[..end].trim_end_matches(['.', ',', ';', ':', '!', '?', '*']);
            let (other, _) = labels.link(address)?;
            let angled = bare.len() != rest.len();
            if angled && !bare[address.len()..].starts_with('>') {
                return None;
            }
            return same(key, &other).then_some(address.len() + if angled { 2 } else { 0 });
        }
        let hash = at + target + rest.find('#')?;
        let (range, reference) = reference_at(text, hash)?;
        let (other, _) = labels.resolve(&reference, scope)?;
        (range.start == at + target && same(key, &other)).then_some(range.len())
    })?;
    Some(at + length)
}

/// `text` as Find should read it: each address of a pull request or an
/// issue, and each reference to one the window knows, as the label it shows,
/// so a search for a title or `#20` reaches a message whose source only holds
/// the address. `None` when nothing in `text` reads otherwise than written.
pub fn rendition(text: &str, labels: &Labels) -> Option<String> {
    if !text.contains("/pull/")
        && !text.contains("/issues/")
        && (labels.knows_none() || !text.contains('#'))
    {
        return None;
    }
    let scope = Scope::of(text, false);
    let mut read = String::with_capacity(text.len());
    let mut relabelled = false;
    let mut at = 0;
    while let Some(found) = text[at..].find(['`', 'h', '#']).map(|index| at + index) {
        let rest = &text[found..];
        if rest.starts_with('#') {
            // An `owner/repo` before the `#` may already be read as written,
            // as it is when it holds an `h`.
            let known = reference_at(text, found)
                .filter(|(range, _)| {
                    !in_link_text(text, found)
                        && (range.start >= at || read.ends_with(&text[range.start..at]))
                })
                .and_then(|(range, reference)| {
                    Some((range, labels.resolve(&reference, &scope)?.0))
                });
            if let Some((range, key)) = known {
                match at.checked_sub(range.start) {
                    Some(read_already) => read.truncate(read.len() - read_already),
                    None => read.push_str(&text[at..range.start]),
                }
                let end = source_echo(text, range.end, &key, labels, &scope).unwrap_or(range.end);
                let label = labels.reference_text(&key, &text[range.clone()]);
                relabelled |= label.as_ref() != &text[range.start..end];
                read.push_str(&label);
                at = end;
            } else {
                read.push_str(&text[at..=found]);
                at = found + 1;
            }
            continue;
        }
        if rest.starts_with('`') {
            // Code, in a span or a fence, shows its addresses as written.
            let fence = &rest[..rest.len() - rest.trim_start_matches('`').len()];
            let end = rest[fence.len()..]
                .find(fence)
                .map_or(found + fence.len(), |close| found + 2 * fence.len() + close);
            read.push_str(&text[at..end]);
            at = end;
            continue;
        }
        if !rest.starts_with("https://") {
            read.push_str(&text[at..=found]);
            at = found + 1;
            continue;
        }
        read.push_str(&text[at..found]);
        // Where an address in prose, an autolink or a link destination ends.
        let end = rest
            .find(|ch: char| {
                ch.is_whitespace() || matches!(ch, '"' | '\'' | '<' | '>' | '`' | ')' | ']' | '|')
            })
            .unwrap_or(rest.len());
        let address = rest[..end].trim_end_matches(['.', ',', ';', ':', '!', '?', '*']);
        // A link shows its own words, which the source already holds, and so
        // does a reference-style link whose definition this is.
        let before = &text[..found];
        let line = before[before.rfind('\n').map_or(0, |at| at + 1)..].trim();
        let destination = before.ends_with("](")
            || before.ends_with("](<")
            || (line.starts_with('[') && line.ends_with("]:"));
        match labels.link(address).filter(|_| !destination) {
            Some((key, kind)) => {
                read.push_str(&labels.label(&key, kind).text);
                relabelled = true;
                let mut after = found + address.len();
                // An autolink's `>` closes it.
                if before.ends_with('<') && text[after..].starts_with('>') {
                    after += 1;
                }
                at =
                    source_echo(text, after, &key, labels, &scope).unwrap_or(found + address.len());
            }
            None => {
                read.push_str(&rest[..end]);
                at = found + end;
            }
        }
    }
    read.push_str(&text[at..]);
    relabelled.then_some(read)
}

/// What a message names that its labels can change: a pull request by its
/// address, or by number.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Named {
    Link(PullRequestKey),
    Reference(Reference),
}

impl From<PullRequestKey> for Named {
    fn from(key: PullRequestKey) -> Self {
        Self::Link(key)
    }
}

/// The references that `text`, a paragraph as shown, makes in its
/// `range`, as [`references_within`] reads them.
pub(crate) fn references(
    text: &str,
    range: Range<usize>,
) -> impl Iterator<Item = (Range<usize>, Reference)> + '_ {
    references_within(text, range, &[])
}

/// Whether `at` in a Markdown source is inside a link's own words, as in
/// `[PR #20](https://example.com)`, which show as written.
fn in_link_text(text: &str, at: usize) -> bool {
    let line = text[..at].rfind('\n').map_or(0, |start| start + 1);
    let end = text[at..].find('\n').map_or(text.len(), |end| at + end);
    let opened = text[line..at]
        .rfind('[')
        .is_some_and(|open| !text[line + open..at].contains(']'));
    opened
        && text[at..end]
            .find(']')
            .is_some_and(|close| matches!(text.as_bytes().get(at + close + 1), Some(b'(' | b'[')))
}

/// The reference whose `#` is at `hash` in a Markdown source, where its
/// emphasis delimiters and an escape before the `#` do not join it to the
/// words beside it.
fn reference_at(text: &str, hash: usize) -> Option<(Range<usize>, Reference)> {
    let end = hash
        + 1
        + text[hash + 1..]
            .bytes()
            .take_while(u8::is_ascii_digit)
            .count();
    references_within(
        text,
        qualifier_floor(text, hash)..end,
        &['*', '_', '~', '\\'],
    )
    .find(|(range, _)| range.end == end)
}

/// Every number a message's source might name a pull request by, whether
/// or not it shows as a reference: more than it shows, never less, since
/// Markdown can join or part what sits beside a `#`. Each `#N` might be in
/// the chat's repository, and in the `owner/repo` written before it.
fn mentions(text: &str) -> impl Iterator<Item = Reference> + '_ {
    let mut from = 0;
    std::iter::from_fn(move || {
        while let Some(hash) = text[from..].find('#').map(|at| from + at) {
            from = hash + 1;
            let digits = text[hash + 1..]
                .bytes()
                .take_while(u8::is_ascii_digit)
                .count();
            let Ok(number) = text[hash + 1..hash + 1 + digits].parse::<u64>() else {
                continue;
            };
            from = hash + 1 + digits;
            let qualified = |before: &str| {
                qualifier(before).map(|(_, owner, name)| Reference {
                    repository: Some((owner.to_lowercase().into(), name.to_lowercase().into())),
                    number,
                })
            };
            let before = &text[qualifier_floor(text, hash)..hash];
            // Shown, `acme/my\_repo#4` reads as `acme/my_repo#4`.
            let unescaped = before
                .contains('\\')
                .then(|| qualified(&before.replace('\\', "")))
                .flatten();
            return Some(
                std::iter::once(Reference {
                    repository: None,
                    number,
                })
                .chain(qualified(before))
                .chain(unescaped),
            );
        }
        None
    })
    .flatten()
}

/// What a message's text names that its labels can change: the pull
/// requests and issues it links to, by address, then the numbers it
/// mentions, in order and without repeats. A bare number names as well what
/// it may mean in the repositories the message's [`Scope`] holds.
pub fn named(text: &str) -> Vec<Named> {
    let mut named = Vec::new();
    named.extend(
        crate::pull_request_signals::pull_request_urls(text)
            .into_iter()
            .chain(crate::pull_request_signals::issue_urls(text))
            .map(Named::Link),
    );
    if text.contains('#') {
        let scope = Scope::of(text, false);
        for reference in mentions(text) {
            if reference.repository.is_none() && !scope.repositories.is_empty() {
                named.extend(scope.qualified(reference.number).map(Named::Reference));
            }
            named.push(Named::Reference(reference));
        }
    }
    deduplicate(&mut named);
    named
}

/// The names in a growing source whose caller has verified every append.
#[derive(Default)]
pub struct NamedLinks {
    bytes: usize,
    last_word_has_marker: bool,
    links: Arc<[Named]>,
}

impl NamedLinks {
    /// Reuse the previous names when the append can neither introduce a name
    /// nor extend one. Appends that can change the message's scope are read
    /// whole, since a new repository hint can qualify an earlier number.
    pub fn update(&mut self, text: &str) -> Arc<[Named]> {
        let suffix = &text[self.bytes..];
        // A possible reference, URL or repository selector has '#' or '/' in
        // its token. Keep watching the previous token until whitespace closes
        // it, since even plain letters can change an unfinished reference.
        let markers = ['#', '/'];
        if !suffix.is_empty() && (self.last_word_has_marker || suffix.contains(markers)) {
            self.links = named(text).into();
            self.last_word_has_marker = suffix
                .rsplit_once(char::is_whitespace)
                .is_none_or(|(_, word)| word.contains(markers));
        }
        self.bytes = text.len();
        self.links.clone()
    }
}

/// Where to read again what a growing message names, once `text` has grown
/// past `scoped` bytes: from the start of the two words before them, which a
/// name still being written, or `-R` and its value, may span.
pub(crate) fn rescan_from(text: &str, scoped: usize) -> usize {
    let mut floor = scoped.saturating_sub(QUALIFIER_BYTES * 2);
    while !text.is_char_boundary(floor) {
        floor += 1;
    }
    let mut at = scoped;
    for _ in 0..2 {
        at = text[floor..at]
            .trim_end()
            .rfind(char::is_whitespace)
            .map_or(floor, |found| floor + found);
    }
    at
}

/// Whether a bare number in `text` means another pull request in scope
/// `after` than in `before`, under `labels`.
pub(crate) fn reads_otherwise(text: &str, labels: &Labels, before: &Scope, after: &Scope) -> bool {
    !labels.knows_none()
        && mentions(text).any(|reference| {
            reference.repository.is_none()
                && labels.resolve(&reference, before) != labels.resolve(&reference, after)
        })
}

/// `named` without repeats, in order.
pub fn deduplicate(named: &mut Vec<Named>) {
    if named.len() < 2 {
        return;
    }
    #[derive(PartialEq, Eq, Hash)]
    enum Seen {
        Link(Id),
        Reference(Reference),
    }
    let mut seen = std::collections::HashSet::new();
    named.retain(|named| {
        seen.insert(match named {
            Named::Link(key) => Seen::Link(Id::of(key)),
            Named::Reference(reference) => Seen::Reference(reference.clone()),
        })
    });
}

/// `title`, whitespace collapsed into single spaces, cut at a word within
/// `limit` characters where one is near, with an ellipsis.
fn shortened(title: &str, limit: usize) -> String {
    let words = title.split_whitespace().collect::<Vec<_>>().join(" ");
    if words.graphemes(true).count() <= limit {
        return words;
    }
    let cut = words
        .grapheme_indices(true)
        .nth(limit - 1)
        .map_or(words.len(), |(at, _)| at);
    let mut kept = &words[..cut];
    // Cut at the last word boundary unless that loses over half of what fits;
    // a cut that falls between words already is one.
    if !words[cut..].starts_with(' ')
        && let Some(space) = kept.rfind(' ')
        && kept[..space].graphemes(true).count() * 2 >= limit
    {
        kept = &kept[..space];
    }
    let kept = kept.trim_end_matches(|ch: char| {
        matches!(
            ch,
            ' ' | ',' | ';' | ':' | '-' | '–' | '—' | '(' | '/' | '.'
        )
    });
    format!("{kept}…")
}

/// Draws a link's state glyph into the room its [`GLYPH_SPACE`] takes, as
/// [`crate::ui_controls::pull_request_state_glyph`] draws one in a list.
pub fn draw_glyph(
    renderer: &mut cosmic::Renderer,
    state: ReferenceState,
    room: iced::Rectangle,
    size: f32,
    theme: &cosmic::Theme,
    clip: iced::Rectangle,
) {
    use iced::advanced::svg::Renderer as _;
    let (icon, color) = (state.icon(), state.color(theme));
    let cosmic::widget::icon::Data::Svg(handle) = icon.handle().data else {
        return;
    };
    // The glyph matches the text's cap height and a little more, and leaves
    // the rest of its room as the gap before the number.
    // A room split across lines is narrower than the glyph, which then
    // overhangs it rather than shrinking.
    let side = (size * 0.9).min(room.height).round();
    let bounds = iced::Rectangle::new(
        iced::Point::new(
            room.x.round(),
            (room.y + (room.height - side) / 2.0).round(),
        ),
        iced::Size::new(side, side),
    );
    renderer.draw_svg(
        iced::advanced::svg::Svg::new(handle).color(color),
        bounds,
        clip,
    );
}

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod fixture {
    use super::*;
    use crate::work::{ConversationPullRequest, PullRequest, Relation, TranscriptCoverage};

    pub fn repository(owner: &str, name: &str) -> GitHubRepoKey {
        GitHubRepoKey::new("github.com", None, owner, name).unwrap()
    }

    pub fn row(
        owner: &str,
        name: &str,
        number: u64,
        known: Option<(&str, PullRequestState, bool)>,
    ) -> ConversationPullRequest {
        ConversationPullRequest {
            repository: repository(owner, name),
            number,
            relation: Relation::Mentioned,
            by_subagent: false,
            current_branch: false,
            pull_request: known.map(|(title, state, draft)| PullRequest {
                number,
                title: title.into(),
                url: format!("https://github.com/{owner}/{name}/pull/{number}"),
                state,
                draft,
                head_oid: String::new(),
                contains_local_head: false,
                checks: None,
                review: None,
                updated_at: String::new(),
                read: None,
            }),
            // Just read, whenever the test runs.
            observed_at_unix_ms: Some(u64::MAX),
            diff: None,
            checks: Vec::new(),
            changed_files: None,
        }
    }

    /// The labels a chat would read with only `list`, the inspector's.
    pub fn of(list: &ConversationPullRequests) -> Labels {
        Labels {
            repository: list.repository.as_ref().map(Repository::of),
            board: Arc::default(),
            conversation: Arc::new(Facts::of_conversation(list, 0)),
            watched: true,
            numbered: Arc::new(Numbered::of_conversation(list)),
            tooled: Arc::default(),
            window: card::Shared::default(),
            live: Live::default(),
        }
    }

    pub fn fixture() -> Labels {
        of(&fixture_list())
    }

    /// An inspector's list naming pull requests in several states.
    pub fn fixture_list() -> ConversationPullRequests {
        ConversationPullRequests {
            issues: Vec::new(),
            generated_at_unix_ms: 0,
            repository: Some(repository("acme", "widgets")),
            pull_requests: vec![
                row(
                    "acme",
                    "widgets",
                    20,
                    Some((
                        "Retry stalled daemon handshakes",
                        PullRequestState::Open,
                        false,
                    )),
                ),
                row(
                    "acme",
                    "widgets",
                    21,
                    Some(("Trim sidebar row padding", PullRequestState::Merged, false)),
                ),
                row(
                    "acme",
                    "widgets",
                    9,
                    Some((
                        "Cache worktree status between scans",
                        PullRequestState::Open,
                        true,
                    )),
                ),
                row(
                    "Acme",
                    "Tools",
                    4,
                    Some(("Old sidebar experiment", PullRequestState::Closed, false)),
                ),
                row(
                    "acme",
                    "widgets",
                    22,
                    Some((
                        "fix(ui): measure the inspector sections rather than estimate their height",
                        PullRequestState::Open,
                        false,
                    )),
                ),
                row("acme", "widgets", 30, None),
            ],
            transcript: TranscriptCoverage::Complete,
            forge_error: None,
            worktrees: Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    /// The conversation the tests' lists are of.
    const CONVERSATION: crate::model::TerminalId =
        crate::model::TerminalId::from_uuid(uuid::Uuid::from_u128(1));
    use super::fixture::{fixture, fixture_list, repository, row};
    use super::*;
    use crate::ui_controls::OPEN_HOLDS_FOR_MS;
    use crate::work::TranscriptCoverage;

    fn key(url: &str) -> PullRequestKey {
        addressed(url).expect("a pull request address").0
    }

    #[test]
    fn only_a_pull_requests_or_an_issues_own_address_is_recognized() {
        let found = key("https://github.com/acme/widgets/pull/20");
        assert_eq!(found.number, 20);
        assert_eq!(found.repository.owner, "acme");
        let kind = |address| addressed(address).map(|(_, kind)| kind);
        assert_eq!(
            kind("https://github.com/acme/widgets/pull/20/"),
            Some(ReferenceKind::PullRequest)
        );
        assert_eq!(
            kind("https://ghe.example.com/acme/widgets/pull/3"),
            Some(ReferenceKind::PullRequest)
        );
        assert_eq!(
            kind("https://github.com/acme/widgets/issues/20"),
            Some(ReferenceKind::Issue)
        );
        // An owner or a repository may be called `pull`.
        assert_eq!(
            addressed("https://github.com/pull/widgets/issues/7"),
            Some((
                PullRequestKey::from_issue_url("https://github.com/pull/widgets/issues/7").unwrap(),
                ReferenceKind::Issue
            ))
        );
        for other in [
            "https://github.com/acme/widgets/pull/20/files",
            "https://github.com/acme/widgets/pull/20#issuecomment-1",
            "https://github.com/acme/widgets/pull/20?w=1",
            "https://github.com/acme/widgets/issues/20#issuecomment-1",
            "https://github.com/acme/widgets/issues/20/timeline",
            "https://github.com/acme/widgets/issues/new",
            "https://github.com/acme/widgets/issues",
            "https://api.github.com/repos/acme/widgets/issues/20",
            "https://github.com/acme/widgets/pull/new",
            "https://github.com/acme/widgets/pull/0",
            "http://github.com/acme/widgets/pull/20",
            "src/pull/20.rs:3",
        ] {
            assert!(addressed(other).is_none(), "{other}");
        }
    }

    #[test]
    fn a_label_names_the_number_state_and_shortened_title() {
        let labels = fixture();
        let open = labels.label(
            &key("https://github.com/acme/widgets/pull/20"),
            ReferenceKind::PullRequest,
        );
        assert_eq!(open.text, "#20\u{a0}Retry stalled daemon handshakes");
        assert_eq!(
            open.glyph,
            Some(ReferenceState::PullRequest(WorktreePullRequestState::Open))
        );
        let draft = labels.label(
            &key("https://github.com/acme/widgets/pull/9"),
            ReferenceKind::PullRequest,
        );
        assert_eq!(
            draft.glyph,
            Some(ReferenceState::PullRequest(WorktreePullRequestState::Draft))
        );
        // Owner and name compare without case, as GitHub's do.
        let merged = labels.label(
            &key("https://github.com/ACME/Widgets/pull/21"),
            ReferenceKind::PullRequest,
        );
        assert_eq!(merged.text, "#21\u{a0}Trim sidebar row padding");
    }

    #[test]
    fn a_tip_gives_the_whole_title_the_state_in_words_and_the_address() {
        let labels = fixture();
        let address = "https://github.com/acme/widgets/pull/9";
        // A small glyph only suggests a state; the tip says it.
        assert_eq!(
            labels
                .label(&key(address), ReferenceKind::PullRequest)
                .tip(address),
            format!("#9 Cache worktree status between scans\nDraft · {address}")
        );
        let address = "https://github.com/acme/widgets/pull/22";
        let long = labels.label(&key(address), ReferenceKind::PullRequest);
        assert!(long.text.ends_with('…'));
        assert_eq!(
            long.tip(address),
            format!(
                "#22 fix(ui): measure the inspector sections rather than estimate their height\nOpen · {address}"
            )
        );
    }

    #[test]
    fn another_repositorys_pull_request_is_named_in_full() {
        let labels = fixture();
        let closed = labels.label(
            &key("https://github.com/acme/tools/pull/4"),
            ReferenceKind::PullRequest,
        );
        assert_eq!(
            closed.text,
            "acme/\u{2060}tools#4\u{a0}Old sidebar experiment"
        );
        assert_eq!(
            closed.glyph,
            Some(ReferenceState::PullRequest(
                WorktreePullRequestState::Closed
            ))
        );
        // The same owner and name on another host is another repository.
        let elsewhere = labels.label(
            &key("https://ghe.example.com/acme/widgets/pull/20"),
            ReferenceKind::PullRequest,
        );
        assert_eq!(elsewhere.text, "acme/\u{2060}widgets#20");
    }

    #[test]
    fn an_unknown_pull_request_reads_as_its_reference_never_its_address() {
        let labels = fixture();
        let unknown = labels.label(
            &key("https://github.com/acme/widgets/pull/30"),
            ReferenceKind::PullRequest,
        );
        assert_eq!((unknown.glyph, unknown.text.as_str()), (None, "#30"));
        assert_eq!(
            unknown.tip("https://github.com/acme/widgets/pull/30"),
            "#30\nState unknown · https://github.com/acme/widgets/pull/30"
        );
        // Before any list arrives the conversation's repository is unknown.
        assert_eq!(
            Labels::default()
                .label(
                    &key("https://github.com/acme/widgets/pull/30"),
                    ReferenceKind::PullRequest
                )
                .text,
            "acme/\u{2060}widgets#30"
        );
    }

    #[test]
    fn a_long_title_is_cut_at_a_word_with_an_ellipsis() {
        assert_eq!(
            shortened(
                "fix(ui): measure the inspector sections rather than estimate their height",
                40
            ),
            "fix(ui): measure the inspector sections…"
        );
        // A single long word is cut where the limit falls.
        let long = "x".repeat(60);
        assert_eq!(shortened(&long, 40), format!("{}…", "x".repeat(39)));
        // Whitespace inside a title never lets the label wrap.
        assert_eq!(shortened("Two\n  lines", 40), "Two lines");
        // Characters, not bytes, are counted.
        let wide = "é".repeat(40);
        assert_eq!(shortened(&wide, 40), wide);
    }

    #[test]
    fn named_pull_requests_are_listed_once() {
        let keys = named(
            "See https://github.com/acme/widgets/pull/20, \
             [again](https://github.com/acme/widgets/pull/20) and https://github.com/acme/tools/pull/4.",
        );
        assert_eq!(
            keys,
            [
                Named::Link(key("https://github.com/acme/widgets/pull/20")),
                Named::Link(key("https://github.com/acme/tools/pull/4")),
            ]
        );
        assert!(named("no links here").is_empty());
    }

    #[test]
    fn append_only_names_match_a_whole_scan_at_every_boundary() {
        let text = concat!(
            "See #20 and #21 in the notes. Then acme/my\\_repo#20x, ",
            "other/tools#20.5 and (https://github.com/acme/widgets/pull/21/files).\n",
            "Try `gh pr view -R other/tools` or `gh api repos/acme/tools/issues/20`.\u{2003}",
            "#1 and #2: 長い答え, with https://ghe.example.com/acme/tools/pull/30?state=1",
        );
        let mut links = NamedLinks::default();
        for end in text.char_indices().map(|(at, _)| at).chain([text.len()]) {
            let prefix = &text[..end];
            assert_eq!(&*links.update(prefix), named(prefix), "{prefix:?}");
        }
    }

    #[test]
    fn plain_appends_reuse_the_named_links() {
        let mut links = NamedLinks::default();
        let mut text = String::from("See https://github.com/acme/tools/pull/20 and #21. ");
        let first = links.update(&text);
        for suffix in ["続き", " here", "\n\nAnother paragraph."] {
            text.push_str(suffix);
            assert!(Arc::ptr_eq(&links.update(&text), &first));
        }
    }

    #[test]
    fn an_inspector_list_replaces_the_one_before_it() {
        let list = |title: &str| ConversationPullRequests {
            issues: Vec::new(),
            generated_at_unix_ms: 0,
            repository: Some(repository("acme", "widgets")),
            pull_requests: vec![row(
                "acme",
                "widgets",
                20,
                Some((title, PullRequestState::Open, false)),
            )],
            transcript: TranscriptCoverage::Complete,
            forge_error: None,
            worktrees: Vec::new(),
        };
        let mut inspected = Inspected::default();
        let board = Board::default();
        let title = |inspected: &Inspected| {
            board
                .labels(None, inspected, &Tooled::default(), true)
                .label(
                    &key("https://github.com/acme/widgets/pull/20"),
                    ReferenceKind::PullRequest,
                )
                .text
        };
        assert!(inspected.accept(CONVERSATION, &Arc::new(list("Third")), 0));
        assert!(
            !inspected.accept(CONVERSATION, &Arc::new(list("Third")), 0),
            "nothing changed"
        );
        assert_eq!(title(&inspected), "#20\u{a0}Third");
        assert!(inspected.accept(CONVERSATION, &Arc::new(list("Again")), 0));
        assert_eq!(title(&inspected), "#20\u{a0}Again");
        // Another conversation's list replaces this one's, whatever its count.
        let other = crate::model::TerminalId::from_uuid(uuid::Uuid::from_u128(2));
        assert!(inspected.accept(other, &Arc::new(list("Other")), 0));
        assert_eq!(inspected.conversation(), Some(other));
        assert_eq!(title(&inspected), "#20\u{a0}Other");
    }

    #[test]
    fn a_poll_rebuilds_only_its_project_and_relabels_only_what_it_changed() {
        let project = |name: &str, numbers: &[(u64, WorktreePullRequestState)]| {
            let id = ProjectId::new();
            let mut sidebar = SidebarProject::new(
                id,
                crate::repository::RepositoryId(id.as_uuid()),
                name.into(),
                format!("/w/{name}").into(),
                Vec::new(),
                Vec::new(),
            );
            sidebar.replace_pull_requests(listing(name, id, numbers));
            sidebar
        };
        let mut projects = [
            project("widgets", &[(20, WorktreePullRequestState::Open)]),
            project("tools", &[(5, WorktreePullRequestState::Open)]),
        ];
        let mut board = Board::default();
        let none = |_| None;
        assert!(board.refresh(&projects, none, just_polled, 0));
        let before = board.labels(None, &Inspected::default(), &Tooled::default(), false);

        // A poll of the first project that saw #21 open and nothing else.
        let first = projects[0].id;
        projects[0].replace_pull_requests(listing(
            "widgets",
            first,
            &[
                (20, WorktreePullRequestState::Open),
                (21, WorktreePullRequestState::Open),
            ],
        ));
        assert!(board.refresh(&projects, none, just_polled, 0));
        let after = board.labels(None, &Inspected::default(), &Tooled::default(), false);
        assert!(Arc::ptr_eq(&before.board[1], &after.board[1]), "tools kept");
        let widgets = |number| key(&format!("https://github.com/acme/widgets/pull/{number}"));
        assert!(before.reads_alike(&after, &widgets(20).into()));
        assert!(!before.reads_alike(&after, &widgets(21).into()));
        assert!(before.reads_alike(&after, &key("https://github.com/acme/tools/pull/5").into()));
        assert!(
            before.reads_alike(&after, &widgets(99).into()),
            "known to neither"
        );

        // A pull request both list reads as the first project says, so the
        // second's poll changes nothing it shows.
        let second = projects[1].id;
        projects[1].replace_pull_requests(
            listing("tools", second, &[(5, WorktreePullRequestState::Open)])
                .into_iter()
                .chain(listing(
                    "widgets",
                    second,
                    &[(20, WorktreePullRequestState::Closed)],
                ))
                .collect(),
        );
        assert!(board.refresh(&projects, none, just_polled, 0));
        let shadowed = board.labels(None, &Inspected::default(), &Tooled::default(), false);
        assert!(after.reads_alike(&shadowed, &widgets(20).into()));
        assert_eq!(
            shadowed
                .label(&widgets(20), ReferenceKind::PullRequest)
                .glyph,
            Some(ReferenceState::PullRequest(WorktreePullRequestState::Open))
        );
    }

    fn just_polled(_: ProjectId) -> Option<u64> {
        Some(0)
    }

    /// What a project's poll lists of `acme/name`.
    fn listing(
        name: &str,
        project: ProjectId,
        numbers: &[(u64, WorktreePullRequestState)],
    ) -> Vec<crate::sidebar::SidebarPullRequest> {
        numbers
            .iter()
            .map(|&(number, state)| {
                let mut row = crate::sidebar::SidebarPullRequest::new(
                    project,
                    number,
                    format!("Change {number}"),
                    format!("https://github.com/acme/{name}/pull/{number}")
                        .parse()
                        .unwrap(),
                    format!("change-{number}"),
                    None,
                    false,
                    crate::sidebar::CheckStatus::Unknown,
                );
                row.state = Some(state);
                row
            })
            .collect()
    }

    #[test]
    fn a_project_listing_labels_a_link_before_the_inspector_does() {
        let project = ProjectId::new();
        let url = "https://github.com/acme/widgets/pull/20";
        let mut row = crate::sidebar::SidebarPullRequest::new(
            project,
            20,
            "Retry stalled daemon handshakes".into(),
            url.parse().unwrap(),
            "retry".into(),
            None,
            false,
            crate::sidebar::CheckStatus::Unknown,
        );
        row.state = Some(WorktreePullRequestState::Merged);
        let mut sidebar = SidebarProject::new(
            project,
            crate::repository::RepositoryId(project.as_uuid()),
            "widgets".into(),
            "/w/widgets".into(),
            Vec::new(),
            Vec::new(),
        );
        let mut board = Board::default();
        let acme_widgets = repository("acme", "widgets");
        let widgets = |_| Some(&acme_widgets);
        assert!(board.refresh(std::slice::from_ref(&sidebar), widgets, just_polled, 0));
        assert!(
            !board.refresh(std::slice::from_ref(&sidebar), widgets, just_polled, 0),
            "unchanged"
        );
        let generation = board.generation();
        sidebar.replace_pull_requests(vec![row.clone()]);
        assert!(board.refresh(std::slice::from_ref(&sidebar), widgets, just_polled, 0));
        assert_eq!(board.generation(), generation + 1);
        // The same list again is no change.
        sidebar.replace_pull_requests(vec![row]);
        assert!(!board.refresh(std::slice::from_ref(&sidebar), widgets, just_polled, 0));

        let mut inspected = Inspected::default();
        inspected.accept(CONVERSATION, &Arc::new(fixture_list()), 0);
        let label = board
            .labels(Some(project), &inspected, &Tooled::default(), true)
            .label(&key(url), ReferenceKind::PullRequest);
        assert_eq!(
            label.glyph,
            Some(ReferenceState::PullRequest(
                WorktreePullRequestState::Merged
            ))
        );
        assert_eq!(label.text, "#20\u{a0}Retry stalled daemon handshakes");
        // A pull request only the inspector listed still reads from it.
        let only_listed = board
            .labels(Some(project), &inspected, &Tooled::default(), true)
            .label(
                &key("https://github.com/acme/widgets/pull/21"),
                ReferenceKind::PullRequest,
            );
        assert_eq!(
            only_listed.glyph,
            Some(ReferenceState::PullRequest(
                WorktreePullRequestState::Merged
            ))
        );
        // One neither holds is its reference alone.
        let unknown = board
            .labels(
                Some(project),
                &Inspected::default(),
                &Tooled::default(),
                false,
            )
            .label(
                &key("https://github.com/acme/widgets/pull/77"),
                ReferenceKind::PullRequest,
            );
        assert_eq!((unknown.glyph, unknown.text.as_str()), (None, "#77"));
    }

    /// The sidebar, Projects and the Work board hold a project's pull
    /// requests by the rule the chat's links follow, from the same poll, so
    /// one pull request never reads as open in one place and as unknown in
    /// another.
    #[test]
    fn the_sidebar_shows_a_state_exactly_while_the_chat_links_do() {
        use WorktreePullRequestState::{Closed, Draft, Merged, Open};
        let id = ProjectId::new();
        let mut project = SidebarProject::new(
            id,
            crate::repository::RepositoryId(id.as_uuid()),
            "widgets".into(),
            "/w/widgets".into(),
            Vec::new(),
            Vec::new(),
        );
        let states = [(20, Open), (21, Merged), (22, Closed), (23, Draft)];
        project.replace_pull_requests(listing("widgets", id, &states));
        let mut projects = [project];
        let polled_at = Some(1_000);
        let nothing = Inspected::default();
        let mut board = Board::default();
        let open_lapse = Open.holds_until(polled_at);
        let closed_lapse = Closed.holds_until(polled_at);
        for now in [
            2_000,
            open_lapse - 1,
            open_lapse,
            closed_lapse - 1,
            closed_lapse,
        ] {
            projects[0].hold_pull_requests(Holds::at(now, polled_at));
            board.refresh(&projects, |_| None, |_| polled_at, now);
            let labels = board.labels(None, &nothing, &Tooled::default(), true);
            for row in projects[0].display_pull_requests() {
                let link = labels
                    .label(&key(row.url.as_str()), ReferenceKind::PullRequest)
                    .glyph;
                assert_eq!(
                    link,
                    row.shown_state().map(ReferenceState::PullRequest),
                    "#{} at {now}",
                    row.number
                );
                assert_eq!(
                    row.state_lapsed(),
                    link.is_none(),
                    "#{} at {now}",
                    row.number
                );
            }
        }
        assert_eq!(
            projects[0]
                .display_pull_requests()
                .iter()
                .map(|row| row.shown_state())
                .collect::<Vec<_>>(),
            [None, Some(Merged), None, None]
        );
    }

    #[test]
    fn a_state_shows_only_while_a_recent_read_confirms_it() {
        use WorktreePullRequestState::{Closed, Draft, Merged, Open};
        let id = ProjectId::new();
        let mut project = SidebarProject::new(
            id,
            crate::repository::RepositoryId(id.as_uuid()),
            "widgets".into(),
            "/w/widgets".into(),
            Vec::new(),
            Vec::new(),
        );
        let states = [(20, Open), (21, Merged), (22, Closed), (23, Draft)];
        project.replace_pull_requests(listing("widgets", id, &states));
        let projects = [project];
        let polled = |_| Some(1_000);
        let mut board = Board::default();
        let shown = |board: &Board, inspected: &Inspected| {
            let labels = board.labels(None, inspected, &Tooled::default(), true);
            [20, 21, 22, 23].map(|number| {
                let label = labels.label(
                    &key(&format!("https://github.com/acme/widgets/pull/{number}")),
                    ReferenceKind::PullRequest,
                );
                assert!(
                    label
                        .text
                        .ends_with(&format!("#{number}\u{a0}Change {number}"))
                );
                label.glyph.map(|state| match state {
                    ReferenceState::PullRequest(state) => state,
                    ReferenceState::Issue(_) => panic!("a pull request's label"),
                })
            })
        };
        let nothing = Inspected::default();
        assert!(board.refresh(&projects, |_| None, polled, 2_000));
        assert_eq!(
            shown(&board, &nothing),
            [Some(Open), Some(Merged), Some(Closed), Some(Draft)]
        );
        // Nothing new is read, and nothing says so: time alone takes the
        // state away, when the index said it would.
        let lapse = board.lapses_at().unwrap();
        assert!(!board.refresh(&projects, |_| None, polled, lapse - 1));
        assert!(board.refresh(&projects, |_| None, polled, lapse));
        assert_eq!(
            shown(&board, &nothing),
            [None, Some(Merged), Some(Closed), None]
        );
        let lapse = board.lapses_at().unwrap();
        assert!(board.refresh(&projects, |_| None, polled, lapse));
        assert_eq!(shown(&board, &nothing), [None, Some(Merged), None, None]);
        assert_eq!(board.lapses_at(), None);

        // While the window's poll is behind, the daemon's fresher read of one
        // shows, until it too is old.
        let mut open = row(
            "acme",
            "widgets",
            20,
            Some(("Named elsewhere", PullRequestState::Open, false)),
        );
        open.observed_at_unix_ms = Some(lapse);
        let list = Arc::new(ConversationPullRequests {
            issues: Vec::new(),
            pull_requests: vec![open],
            ..fixture_list()
        });
        let mut inspected = Inspected::default();
        assert!(inspected.accept(CONVERSATION, &list, lapse));
        let before = board.labels(None, &inspected, &Tooled::default(), true);
        assert_eq!(shown(&board, &inspected)[0], Some(Open));
        let lapse = inspected.lapses_at().unwrap();
        inspected.lapse(lapse - 1);
        assert_eq!(shown(&board, &inspected)[0], Some(Open));
        inspected.lapse(lapse);
        assert_eq!(shown(&board, &inspected)[0], None);
        let after = board.labels(None, &inspected, &Tooled::default(), true);
        let link = key("https://github.com/acme/widgets/pull/20").into();
        assert!(!before.reads_alike(&after, &link), "drawn again");

        // The poll succeeding again confirms the same rows.
        assert!(board.refresh(&projects, |_| None, |_| Some(lapse), lapse));
        assert_eq!(shown(&board, &inspected)[0], Some(Open));

        // A merge the poll has not seen yet shows at once, and stays.
        let polled = board.labels(None, &inspected, &Tooled::default(), true);
        let merged = row(
            "acme",
            "widgets",
            20,
            Some(("Named elsewhere", PullRequestState::Merged, false)),
        );
        let list = Arc::new(ConversationPullRequests {
            issues: Vec::new(),
            pull_requests: vec![merged],
            ..fixture_list()
        });
        assert!(inspected.accept(CONVERSATION, &list, lapse));
        assert_eq!(shown(&board, &inspected)[0], Some(Merged));
        let seen = board.labels(None, &inspected, &Tooled::default(), true);
        assert!(!polled.reads_alike(&seen, &link), "drawn again");
    }

    #[test]
    fn a_pull_request_only_an_unwatched_list_names_keeps_its_title_without_a_state() {
        let mut inspected = Inspected::default();
        inspected.accept(CONVERSATION, &Arc::new(fixture_list()), 0);
        let board = Board::default();
        let url = "https://github.com/acme/widgets/pull/20";
        let watched = board.labels(None, &inspected, &Tooled::default(), true);
        let unwatched = board.labels(None, &inspected, &Tooled::default(), false);
        let label = unwatched.label(&key(url), ReferenceKind::PullRequest);
        assert_eq!(label.glyph, None);
        assert_eq!(
            label.text,
            watched.label(&key(url), ReferenceKind::PullRequest).text
        );
        assert!(
            label.tip(url).contains("State unknown"),
            "{}",
            label.tip(url)
        );
        assert!(!watched.reads_alike(&unwatched, &key(url).into()));
        assert!(watched.reads_alike(
            &board.labels(None, &inspected, &Tooled::default(), true),
            &key(url).into()
        ));
        // One no source names reads the same either way.
        let unknown = key("https://github.com/acme/widgets/pull/77");
        assert!(watched.reads_alike(&unwatched, &unknown.into()));
    }

    /// The one paragraph `markdown` parses to, with the fixture's labels.
    fn paragraph(markdown: &str) -> super::super::markdown::Text {
        let content =
            super::super::markdown::Content::parse_labelled(markdown, Arc::new(fixture()));
        let [super::super::markdown::Item::Paragraph(text)] = content.items() else {
            panic!("one paragraph: {:?}", content.items().len());
        };
        text.clone()
    }

    fn copied(text: &super::super::markdown::Text, range: std::ops::Range<usize>) -> String {
        let plain = text.plain();
        match text.inlines() {
            Some(inlines) => inlines.copy(&plain, range),
            None => plain[range].to_owned(),
        }
    }

    const OPEN: &str = "https://github.com/acme/widgets/pull/20";

    #[test]
    fn a_bare_address_reads_as_its_label_and_copies_as_itself() {
        let source = format!("Opened {OPEN}, then <https://github.com/acme/tools/pull/4>.");
        let text = paragraph(&source);
        let plain = text.plain();
        assert_eq!(
            &*plain,
            "Opened \u{2007}\u{2007}#20\u{a0}Retry stalled daemon handshakes, \
             then \u{2007}\u{2007}acme/\u{2060}tools#4\u{a0}Old sidebar experiment."
        );
        // Every part of a label opens its pull request.
        let style = crate::design::markdown_settings(
            &cosmic::Theme::dark(),
            crate::design::TEXT_TRANSCRIPT,
        )
        .style;
        let spans = text.spans(style);
        let linked = spans
            .iter()
            .filter(|span| span.link.as_deref() == Some(OPEN))
            .map(|span| span.text.as_ref())
            .collect::<String>();
        assert_eq!(
            linked,
            "\u{2007}\u{2007}#20\u{a0}Retry stalled daemon handshakes"
        );
        let inlines = text.inlines().expect("labelled links");
        assert_eq!(inlines.glyphs.len(), 2);
        assert_eq!(
            inlines.glyphs[0].1,
            ReferenceState::PullRequest(WorktreePullRequestState::Open)
        );
        // The glyph is drawn over its own room.
        assert_eq!(spans[inlines.glyphs[0].0].text.as_ref(), GLYPH_SPACE);
        assert!(
            inlines
                .tip(inlines.glyphs[1].0)
                .unwrap()
                .text()
                .contains("Closed")
        );
        // Copy gives the source's addresses back, whole even when only part
        // of a label is selected.
        assert_eq!(
            copied(&text, 0..plain.len()),
            format!("Opened {OPEN}, then https://github.com/acme/tools/pull/4.")
        );
        let within = plain.find("stalled").unwrap();
        assert_eq!(copied(&text, within..within + 3), OPEN);
        assert_eq!(copied(&text, 0..6), "Opened");
    }

    #[test]
    fn a_link_with_its_own_words_keeps_them_after_the_glyph() {
        let text = paragraph(&format!("Fixed in [the **retry** change]({OPEN})."));
        let plain = text.plain();
        assert_eq!(&*plain, "Fixed in \u{2007}\u{2007}the retry change.");
        let style = crate::design::markdown_settings(
            &cosmic::Theme::dark(),
            crate::design::TEXT_TRANSCRIPT,
        )
        .style;
        // The author's emphasis survives.
        let spans = text.spans(style);
        assert!(spans.iter().any(|span| {
            span.text.as_ref() == "retry"
                && span.link.as_deref() == Some(OPEN)
                && span
                    .font
                    .is_some_and(|font| font.weight == iced::font::Weight::Bold)
        }));
        // The glyph's room copies as nothing; the words as they are.
        assert_eq!(copied(&text, 0..plain.len()), "Fixed in the retry change.");
        let inlines = text.inlines().unwrap();
        assert!(
            inlines
                .tip(inlines.glyphs[0].0)
                .unwrap()
                .text()
                .starts_with("#20 Retry")
        );
    }

    #[test]
    fn a_link_with_code_in_its_words_has_one_glyph_before_them() {
        for source in [
            format!("[the `retry` fix]({OPEN})"),
            format!("[`retry` fix]({OPEN})"),
        ] {
            let text = paragraph(&source);
            let plain = text.plain();
            assert!(plain.starts_with(GLYPH_SPACE), "{plain:?}");
            assert_eq!(plain.matches(GLYPH_SPACE).count(), 1, "{plain:?}");
            assert_eq!(text.inlines().unwrap().glyphs.len(), 1);
        }
        // Wholly code, it is the author's literal text.
        let text = paragraph(&format!("[`{OPEN}`]({OPEN})"));
        assert!(text.inlines().is_none());
    }

    #[test]
    fn find_reads_a_labels_joining_spaces_as_spaces() {
        let text = paragraph(OPEN);
        assert!(super::super::find::first(&text.plain(), "#20 retry stalled").is_some());
        let text = paragraph("https://github.com/acme/tools/pull/4");
        assert!(super::super::find::first(&text.plain(), "acme/tools#4 old").is_some());
    }

    #[test]
    fn find_reads_a_messages_addresses_as_their_labels() {
        let labels = fixture();
        assert_eq!(
            rendition(
                &format!(
                    "Opened {OPEN}, see <https://github.com/acme/tools/pull/4> and {OPEN}/files."
                ),
                &labels
            )
            .as_deref(),
            Some(
                "Opened #20\u{a0}Retry stalled daemon handshakes, see \
                 <acme/\u{2060}tools#4\u{a0}Old sidebar experiment> and \
                 https://github.com/acme/widgets/pull/20/files."
            )
        );
        assert_eq!(rendition("No pull requests here.", &labels), None);
        // What shows as written is read as written.
        for source in [
            format!("Run `gh pr view {OPEN}`."),
            format!("```\ngh pr view {OPEN}\n```"),
            format!("See [the retry change]({OPEN})."),
            format!("See [the retry change](<{OPEN}>)."),
            format!("See [the retry change][retry].\n\n[retry]: {OPEN}"),
        ] {
            assert_eq!(rendition(&source, &labels), None, "{source}");
        }
        // A lone backtick is not code.
        assert_eq!(
            rendition(&format!("A ` then {OPEN}"), &labels).as_deref(),
            Some("A ` then #20\u{a0}Retry stalled daemon handshakes")
        );
        assert_eq!(
            rendition("https://github.com/acme/widgets/pull/20/files", &labels),
            None
        );
    }

    #[test]
    fn a_title_cannot_reorder_or_break_the_sentence_around_it() {
        assert_eq!(
            displayable("Fix\u{202e}txt.exe\u{2069} the\u{7}\u{200f} parser\nnow"),
            "Fixtxt.exe the parser\nnow"
        );
    }

    #[test]
    fn a_label_breaks_only_between_its_titles_words() {
        let labels = fixture();
        for (url, words) in [
            (
                "https://github.com/acme/tools/pull/4",
                ["sidebar", "experiment"].as_slice(),
            ),
            (
                "https://github.com/acme/widgets/pull/22",
                ["measure", "the", "inspector", "sections…"].as_slice(),
            ),
        ] {
            let label = labels.label(&key(url), ReferenceKind::PullRequest).text;
            let breaks = unicode_linebreak::linebreaks(&label)
                .map(|(at, _)| at)
                .collect::<Vec<_>>();
            // Never after the glyph's number, inside `owner/repo` or in the
            // first word; only before each later word, and at the end.
            let expected = words
                .iter()
                .map(|word| label.find(&format!(" {word}")).unwrap() + 1)
                .chain([label.len()])
                .collect::<Vec<_>>();
            assert_eq!(breaks, expected, "{label:?}");
        }
    }

    #[test]
    fn other_links_and_code_stay_as_written() {
        for source in [
            format!("`{OPEN}`"),
            format!("{OPEN}/files"),
            "`https://github.com/acme/widgets/issues/20`".to_owned(),
            "https://github.com/acme/widgets/issues/20#issuecomment-1".to_owned(),
            // Gitea, Forgejo and others write an issue's address alike.
            "https://codeberg.org/acme/widgets/issues/20".to_owned(),
            "[docs](https://example.com/pull/20)".to_owned(),
        ] {
            let text = paragraph(&source);
            assert!(text.inlines().is_none(), "{source}");
            assert!(!text.plain().contains(GLYPH_SPACE), "{source}");
        }
        for (source, shown) in [
            (format!("`{OPEN}`"), OPEN.to_owned()),
            (format!("{OPEN}/files"), format!("{OPEN}/files")),
        ] {
            assert_eq!(&*paragraph(&source).plain(), shown);
        }
    }

    #[test]
    fn an_unknown_pull_request_still_reads_as_a_reference_without_a_glyph() {
        let text = paragraph("https://github.com/acme/widgets/pull/30");
        assert_eq!(&*text.plain(), "#30");
        let inlines = text
            .inlines()
            .expect("the reference stands for the address");
        assert!(inlines.glyphs.is_empty(), "{:?}", inlines.glyphs);
        assert_eq!(
            inlines.tips[0].1.text(),
            "#30\nState unknown · https://github.com/acme/widgets/pull/30"
        );
    }

    /// The references `text` shows, as written.
    fn shown_references(text: &str) -> Vec<&str> {
        references(text, 0..text.len())
            .map(|(range, _)| &text[range])
            .collect()
    }

    #[test]
    fn a_reference_is_a_whole_token_as_github_links_one() {
        for (text, found) in [
            ("#13076, with 6 brokers in beta.", ["#13076"].as_slice()),
            ("(#12)", &["#12"]),
            ("Fixed in #12.", &["#12"]),
            ("#12: done", &["#12"]),
            ("#12, #14's", &["#12", "#14"]),
            ("#12.", &["#12"]),
            ("\"#12\" and '#13'", &["#12", "#13"]),
            ("acme/tools#4, then #5", &["acme/tools#4", "#5"]),
            ("see Acme-Co/the.repo_v2#4", &["Acme-Co/the.repo_v2#4"]),
            ("—#12", &["#12"]),
            ("#20-#21", &["#20", "#21"]),
            ("修复#12。", &["#12"]),
            ("（#12）", &["#12"]),
            ("x-acme/tools#4", &["x-acme/tools#4"]),
        ] {
            assert_eq!(shown_references(text), found, "{text}");
        }
        for text in [
            "#13076abc",
            "abc#12",
            "é#12",
            "##12",
            "#0",
            "#012",
            "#12.5",
            "#12/files",
            "#12_x",
            "&#12;",
            "https://example.com/docs#12",
            "example.com/#12",
            "github.com/acme/tools#4",
            "-acme/tools#4",
            "acme-/tools#4",
            "C#12",
            "#",
            "# 12",
            "#1234567890123",
            "v1.#12",
        ] {
            assert_eq!(shown_references(text), Vec::<&str>::new(), "{text}");
        }
        // A long run of name characters is never read whole, nor taken for an
        // owner cut short.
        let long = format!("{}/b#1 {}-acme/b#2", "a".repeat(10_000), "o".repeat(200));
        assert_eq!(shown_references(&long), Vec::<&str>::new());
        // The range bounds what is read; what is beside it still counts.
        let text = "abc#12 #13";
        assert_eq!(
            references(text, 3..text.len())
                .map(|(range, _)| &text[range])
                .collect::<Vec<_>>(),
            ["#13"]
        );
    }

    const REFERENCES: &str = "Fixed by #20, see (#21) and Acme/Widgets#9; #30 and #99 are issues.";

    #[test]
    fn a_known_reference_reads_and_opens_as_its_pull_request() {
        let text = paragraph(REFERENCES);
        let plain = text.plain();
        assert_eq!(
            &*plain,
            "Fixed by \u{2007}\u{2007}#20, see (\u{2007}\u{2007}#21) and \
             \u{2007}\u{2007}Acme/\u{2060}Widgets#9; #30 and #99 are issues."
        );
        let style = crate::design::markdown_settings(
            &cosmic::Theme::dark(),
            crate::design::TEXT_TRANSCRIPT,
        )
        .style;
        let spans = text.spans(style);
        let linked = |address: &str| {
            spans
                .iter()
                .filter(|span| span.link.as_deref() == Some(address))
                .map(|span| span.text.as_ref())
                .collect::<String>()
        };
        assert_eq!(linked(OPEN), "\u{2007}\u{2007}#20");
        assert_eq!(
            linked("https://github.com/acme/widgets/pull/9"),
            "\u{2007}\u{2007}Acme/\u{2060}Widgets#9"
        );
        // Neither unknown number is a link: it may be an issue.
        assert!(spans.iter().all(|span| {
            span.link.is_none() || !(span.text.contains("#30") || span.text.contains("#99"))
        }));
        let inlines = text.inlines().expect("labelled references");
        assert_eq!(
            inlines
                .glyphs
                .iter()
                .map(|(_, state)| *state)
                .collect::<Vec<_>>(),
            [
                WorktreePullRequestState::Open,
                WorktreePullRequestState::Merged,
                WorktreePullRequestState::Draft
            ]
            .map(ReferenceState::PullRequest)
        );
        assert_eq!(
            inlines.tip(inlines.glyphs[0].0).unwrap().text(),
            format!("#20 Retry stalled daemon handshakes\nOpen · {OPEN}")
        );
        // Copy gives back what the agent wrote, whole even when only part of
        // a label is selected.
        assert_eq!(copied(&text, 0..plain.len()), REFERENCES);
        let within = plain.find("#20").unwrap();
        assert_eq!(copied(&text, within + 1..within + 2), "#20");
        let within = plain.find("#9").unwrap();
        assert_eq!(copied(&text, within + 1..within + 2), "Acme/Widgets#9");
    }

    fn issue(number: u64, title: &str, state: IssueState) -> ConversationIssue {
        ConversationIssue {
            repository: fixture::repository("acme", "widgets"),
            number,
            title: title.into(),
            url: format!("https://github.com/acme/widgets/issues/{number}"),
            state,
            author: Some("reporter".into()),
            updated_at: "2026-11-02T00:00:00Z".into(),
            // Just read, whenever the test runs.
            observed_at_unix_ms: Some(u64::MAX),
        }
    }

    /// GitHub numbers issues with pull requests, so `#30` may be either: one
    /// the daemon read as an issue links to the issue, with its own glyph,
    /// says its state in words, and opens its card as an issue's.
    #[test]
    fn a_reference_to_an_issue_reads_and_opens_as_that_issue() {
        let mut list = fixture::fixture_list();
        list.issues = vec![
            issue(31, "Sidebar flickers on resize", IssueState::Open),
            issue(32, "Support Windows paths", IssueState::NotPlanned),
        ];
        let labels = Arc::new(fixture::of(&list));
        let content = super::super::markdown::Content::parse_labelled(
            "Fixed by #20; #31 and #32 are issues, #99 is unknown.",
            labels.clone(),
        );
        let [super::super::markdown::Item::Paragraph(text)] = content.items() else {
            panic!("one paragraph");
        };
        let style = crate::design::markdown_settings(
            &cosmic::Theme::dark(),
            crate::design::TEXT_TRANSCRIPT,
        )
        .style;
        let spans = text.spans(style);
        let linked = |address: &str| {
            spans
                .iter()
                .filter(|span| span.link.as_deref() == Some(address))
                .map(|span| span.text.as_ref())
                .collect::<String>()
        };
        let open_issue = "https://github.com/acme/widgets/issues/31";
        let declined = "https://github.com/acme/widgets/issues/32";
        assert_eq!(linked(open_issue), "\u{2007}\u{2007}#31");
        assert_eq!(linked(declined), "\u{2007}\u{2007}#32");
        assert!(
            spans
                .iter()
                .all(|span| span.link.is_none() || !span.text.contains("#99"))
        );
        let inlines = text.inlines().expect("labelled references");
        assert_eq!(
            inlines
                .glyphs
                .iter()
                .map(|(_, state)| *state)
                .collect::<Vec<_>>(),
            [
                ReferenceState::PullRequest(WorktreePullRequestState::Open),
                ReferenceState::Issue(IssueState::Open),
                ReferenceState::Issue(IssueState::NotPlanned),
            ]
        );
        let tip = inlines.tip(inlines.glyphs[2].0).unwrap();
        assert_eq!(
            tip.text(),
            format!("#32 Support Windows paths\nClosed as not planned · {declined}")
        );
        assert_eq!(tip.card().kind, ReferenceKind::Issue);
        let card = labels.card(tip.key(), ReferenceKind::PullRequest, declined);
        assert_eq!(
            (
                card.kind,
                card.state,
                card.address.as_str(),
                card.title.as_deref(),
                card.author.as_deref(),
            ),
            (
                ReferenceKind::Issue,
                Some(ReferenceState::Issue(IssueState::NotPlanned)),
                declined,
                Some("Support Windows paths"),
                Some("reporter"),
            )
        );
        // An issue has no checks, review or mergeability to show.
        assert!(card.status.is_empty());
        // Copy gives back what the agent wrote.
        assert_eq!(
            copied(text, 0..text.plain().len()),
            "Fixed by #20; #31 and #32 are issues, #99 is unknown."
        );
    }

    /// An issue's state lapses as an open pull request's does once nothing
    /// keeps it current, keeping its link and title.
    #[test]
    fn an_issue_s_state_shows_only_while_a_recent_read_confirms_it() {
        let mut list = fixture::fixture_list();
        let mut stale = issue(31, "Sidebar flickers on resize", IssueState::Open);
        stale.observed_at_unix_ms = Some(1_000);
        list.issues = vec![stale];
        let mut inspected = Inspected::default();
        let conversation = crate::model::TerminalId::new();
        assert!(inspected.accept(conversation, &Arc::new(list), 2_000));
        assert_eq!(inspected.lapses_at(), Some(1_000 + OPEN_HOLDS_FOR_MS));
        let board = Board::default();
        let labels = board.labels(None, &inspected, &Tooled::default(), true);
        let key =
            PullRequestKey::from_issue_url("https://github.com/acme/widgets/issues/31").unwrap();
        let label = labels.label(&key, ReferenceKind::PullRequest);
        assert_eq!(label.glyph, Some(ReferenceState::Issue(IssueState::Open)));
        assert_eq!(label.kind, ReferenceKind::Issue);
        inspected.lapse(1_000 + OPEN_HOLDS_FOR_MS);
        let label = board
            .labels(None, &inspected, &Tooled::default(), true)
            .label(&key, ReferenceKind::PullRequest);
        assert_eq!((label.glyph, label.kind), (None, ReferenceKind::Issue));
        assert_eq!(label.title.as_deref(), Some("Sidebar flickers on resize"));
    }

    /// An issue's address, bare or behind words of its own, reads as a bare
    /// `#31` does: the issue's glyph and number, and its title where the
    /// address stands alone. One no source knows reads as its number, and
    /// its card as an issue's; one whose number GitHub says is a pull
    /// request reads as that pull request. Copy and Find read them as the
    /// pull requests' addresses are read.
    #[test]
    fn an_issue_s_address_reads_and_opens_as_that_issue() {
        let mut list = fixture::fixture_list();
        list.issues = vec![issue(31, "Sidebar flickers on resize", IssueState::Open)];
        let labels = Arc::new(fixture::of(&list));
        let issue_at = |number: u64| format!("https://github.com/acme/widgets/issues/{number}");
        let source = format!(
            "Filed {}, see [the request]({}), <{}> and {}.",
            issue_at(31),
            issue_at(31),
            issue_at(77),
            issue_at(20),
        );
        let content = super::super::markdown::Content::parse_labelled(&source, labels.clone());
        let [super::super::markdown::Item::Paragraph(text)] = content.items() else {
            panic!("one paragraph");
        };
        assert_eq!(
            &*text.plain(),
            "Filed \u{2007}\u{2007}#31\u{a0}Sidebar flickers on resize, \
             see \u{2007}\u{2007}the request, #77 and \
             \u{2007}\u{2007}#20\u{a0}Retry stalled daemon handshakes."
        );
        let inlines = text.inlines().expect("labelled links");
        assert_eq!(
            inlines
                .glyphs
                .iter()
                .map(|(_, state)| *state)
                .collect::<Vec<_>>(),
            [
                ReferenceState::Issue(IssueState::Open),
                ReferenceState::Issue(IssueState::Open),
                ReferenceState::PullRequest(WorktreePullRequestState::Open),
            ]
        );
        let tip = inlines.tip(inlines.glyphs[0].0).unwrap();
        assert_eq!(
            tip.text(),
            format!(
                "#31 Sidebar flickers on resize\nOpen issue · {}",
                issue_at(31)
            )
        );
        assert_eq!(tip.card().kind, ReferenceKind::Issue);
        // The unknown issue's label has no glyph, but still links.
        let plain = text.plain();
        let style = crate::design::markdown_settings(
            &cosmic::Theme::dark(),
            crate::design::TEXT_TRANSCRIPT,
        )
        .style;
        let spans = text.spans(style);
        assert!(
            spans
                .iter()
                .any(|span| span.text.contains("#77")
                    && span.link.as_deref() == Some(&*issue_at(77)))
        );
        let card = labels.card(
            &PullRequestKey::from_issue_url(&issue_at(77)).unwrap(),
            ReferenceKind::Issue,
            &issue_at(77),
        );
        assert_eq!(
            (card.kind, card.state, card.address.as_str()),
            (ReferenceKind::Issue, None, &*issue_at(77))
        );
        assert_eq!(
            copied(text, 0..plain.len()),
            format!(
                "Filed {}, see the request, {} and {}.",
                issue_at(31),
                issue_at(77),
                issue_at(20)
            )
        );
        assert_eq!(
            rendition(&source, &labels).as_deref(),
            Some(&*format!(
                "Filed #31\u{a0}Sidebar flickers on resize, see [the request]({}), \
                 <#77> and #20\u{a0}Retry stalled daemon handshakes.",
                issue_at(31)
            ))
        );
        // A change to what is known of any of them draws the message again.
        let numbers = named(&source)
            .into_iter()
            .filter_map(|named| match named {
                Named::Link(key) => Some(key.number),
                Named::Reference(_) => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(numbers, [31, 77, 20]);
    }

    #[test]
    fn a_qualified_reference_to_the_chats_own_repository_keeps_its_spelling() {
        let text = paragraph("Landed as Acme/Widgets#21.");
        assert_eq!(
            &*text.plain(),
            "Landed as \u{2007}\u{2007}Acme/\u{2060}Widgets#21."
        );
        assert_eq!(
            copied(&text, 0..text.plain().len()),
            "Landed as Acme/Widgets#21."
        );
    }

    /// The fixture's labels, whose conversation also named pull requests in
    /// other repositories, `octo/stats#20` among them unless `titled` is
    /// `None`.
    fn with_elsewhere(titled: Option<Option<&str>>) -> Labels {
        let mut list = fixture_list();
        if let Some(title) = titled {
            list.pull_requests.push(row(
                "octo",
                "stats",
                20,
                title.map(|title| (title, PullRequestState::Merged, false)),
            ));
        }
        list.pull_requests.push(row(
            "octo",
            "stats",
            7,
            Some(("Count co-authored commits", PullRequestState::Open, false)),
        ));
        fixture::of(&list)
    }

    fn shown(markdown: &str, labels: Labels) -> String {
        let content = super::super::markdown::Content::parse_labelled(markdown, Arc::new(labels));
        let [super::super::markdown::Item::Paragraph(text)] = content.items() else {
            panic!("one paragraph: {:?}", content.items().len());
        };
        text.plain().to_string()
    }

    const OWN_20: &str = "\u{2007}\u{2007}#20";

    #[test]
    fn a_bare_number_in_a_message_only_about_its_own_repository_reads_there() {
        const OWN_21: &str = "\u{2007}\u{2007}#21";
        for (source, after) in [
            ("Fixed by #20.", ".".to_owned()),
            (
                "Fixed by #20, after Acme/Widgets#21.",
                ", after \u{2007}\u{2007}Acme/\u{2060}Widgets#21.".to_owned(),
            ),
            (
                "Fixed by #20, after https://github.com/acme/widgets/pull/21.",
                format!(", after {OWN_21}\u{a0}Trim sidebar row padding."),
            ),
            // Neither a page of another repository nor another tool's `-R`
            // says anything of a number.
            (
                "Fixed by #20, see https://github.com/octo/stats/blob/main/README.md",
                ", see https://github.com/octo/stats/blob/main/README.md".to_owned(),
            ),
            (
                "Fixed by #20, as `ls -R octo/stats` shows.",
                ", as ls -R octo/stats shows.".to_owned(),
            ),
        ] {
            assert_eq!(
                shown(source, fixture()),
                format!("Fixed by {OWN_20}{after}"),
                "{source}"
            );
        }
    }

    #[test]
    fn a_bare_number_the_message_names_in_another_repository_reads_there() {
        // The chat's repository has a #20 too, which must not be shown.
        for source in [
            "octo/stats#20 started it, and #20 still says so.",
            "https://github.com/octo/stats/pull/20 started it, and #20 still says so.",
            "https://github.com/octo/stats/issues/20 started it, and #20 still says so.",
            "`gh api repos/octo/stats/pulls/20` started it, and #20 still says so.",
        ] {
            let plain = shown(source, with_elsewhere(Some(Some("Drop the author filter"))));
            assert!(
                plain.ends_with(
                    "started it, and \u{2007}\u{2007}octo/\u{2060}stats#20 still says so."
                ),
                "{source}: {plain}"
            );
            // Unknown there, it stays as written rather than reading as the
            // chat's own #20.
            let plain = shown(source, fixture());
            assert!(
                plain.ends_with("started it, and #20 still says so."),
                "{source}: {plain}"
            );
        }
        // Another repository named by another of its numbers, or as `gh`'s
        // `-R` or API path, leaves a bare number ambiguous, however well the
        // window knows that repository's pull request by it.
        for source in [
            "octo/stats#5 led to #20.",
            "Ran `gh pr view 5 -R octo/stats` before #20.",
            "Ran `gh api repos/octo/stats/commits` before #20.",
        ] {
            let plain = shown(source, on_the_board());
            assert!(plain.ends_with("#20."), "{source}: {plain}");
            assert!(!plain.contains("Twenty"), "{source}: {plain}");
        }
        // A directory of that name is not a repository.
        assert_eq!(
            shown("See ~/src/ repos/octo/stats and #20.", fixture()),
            format!("See ~/src/ repos/octo/stats and {OWN_20}.")
        );
        // Text before an address need not be ASCII.
        for (text, numbered) in [
            ("参见https://github.com/octo/stats/pull/20 与 #20", 1),
            ("（https://github.com/octo/stats/pull/20）#20", 1),
            ("参见github.com/octo/stats/pull/20 与 #20", 0),
        ] {
            assert_eq!(Scope::of(text, false).numbered.len(), numbered, "{text}");
        }
    }

    #[test]
    fn a_bare_number_the_conversation_named_in_another_repository_reads_there() {
        // The conversation's tool calls named octo/stats#20, as a `gh pr view
        // 20 -R octo/stats` does, though this message names no repository.
        let plain = shown(
            "As #20's own caveats say.",
            with_elsewhere(Some(Some("Drop the author filter"))),
        );
        assert_eq!(
            plain,
            "As \u{2007}\u{2007}octo/\u{2060}stats#20's own caveats say."
        );
        // Named there but not read from GitHub, it stays as written.
        assert_eq!(
            shown("As #20's own caveats say.", with_elsewhere(Some(None))),
            "As #20's own caveats say."
        );
        // A number it named only in the chat's own repository reads there.
        assert_eq!(
            shown("As #21 says.", with_elsewhere(Some(None))),
            "As \u{2007}\u{2007}#21 says."
        );
        // A pull request of the chat's own that the conversation worked on is
        // as likely meant as the other repository's, so neither is shown.
        let mut list = fixture_list();
        list.pull_requests[0].relation = crate::work::Relation::Created;
        list.pull_requests.push(row(
            "octo",
            "stats",
            20,
            Some(("Drop the author filter", PullRequestState::Merged, false)),
        ));
        assert_eq!(
            shown("As #20's own caveats say.", fixture::of(&list)),
            "As #20's own caveats say."
        );
        // One it worked on and nothing else names reads as its own.
        list.pull_requests.pop();
        assert_eq!(
            shown("As #20 says.", fixture::of(&list)),
            format!("As {OWN_20} says.")
        );
        // A message pointing at a repository the conversation never named
        // this number in leaves it ambiguous.
        assert_eq!(
            shown(
                "Ran `gh api repos/acme/tools/commits`; #20 says so.",
                with_elsewhere(Some(Some("Drop the author filter")))
            ),
            "Ran gh api repos/acme/tools/commits; #20 says so."
        );
        // One it did name the number in agrees with it.
        assert!(
            shown(
                "Ran `gh api repos/octo/stats/commits`; #20 says so.",
                with_elsewhere(Some(Some("Drop the author filter")))
            )
            .contains("\u{2007}\u{2007}octo/\u{2060}stats#20 says")
        );
        // What the message itself names comes first.
        assert_eq!(
            shown(
                "Acme/Widgets#20 is it: #20 retries.",
                with_elsewhere(Some(Some("Drop the author filter")))
            ),
            format!("\u{2007}\u{2007}Acme/\u{2060}Widgets#20 is it: {OWN_20} retries.")
        );
    }

    /// The fixture's labels, with a project of the window listing
    /// `octo/stats#20` and `acme/tools#20`, which the conversation never named.
    fn on_the_board() -> Labels {
        let fact = |owner: &str, name: &str| {
            let address = format!("https://github.com/{owner}/{name}/pull/20");
            (
                Id::of(&key(&address)),
                Fact {
                    title: format!("Twenty in {name}"),
                    glyph: Some(ReferenceState::PullRequest(WorktreePullRequestState::Open)),
                    kind: ReferenceKind::PullRequest,
                    address: Arc::from(address),
                    details: card::Details::default(),
                },
            )
        };
        let facts = Facts(
            [fact("octo", "stats"), fact("acme", "tools")]
                .into_iter()
                .collect(),
        );
        Labels {
            board: Arc::new([Arc::new(facts)]),
            ..fixture()
        }
    }

    /// A shell command the chat ran, `id` among its items, that exited with
    /// `exit` once it settled.
    fn ran(
        id: &str,
        command: &str,
        output: &str,
        status: crate::chat::ToolStatus,
        exit: Option<i32>,
    ) -> Arc<crate::chat::Item> {
        Arc::new(crate::chat::Item {
            started_at: None,
            id: id.into(),
            role: crate::chat::Role::Assistant,
            content: crate::chat::ItemContent::Command {
                label: String::new(),
                command: command.into(),
                working_directory: String::new(),
                action: crate::chat::CommandAction::Run,
                status,
                exit_code: exit,
                duration_ms: None,
                output: output.into(),
            },
            at: None,
        })
    }

    /// A settled command that succeeded.
    fn succeeded(id: &str, command: &str) -> Arc<crate::chat::Item> {
        ran(id, command, "", crate::chat::ToolStatus::Succeeded, Some(0))
    }

    fn snapshot(items: &[Arc<crate::chat::Item>]) -> crate::chat::Snapshot {
        crate::chat::Snapshot {
            items: items.to_vec(),
            ..Default::default()
        }
    }

    fn conversation(n: u128) -> crate::model::TerminalId {
        crate::model::TerminalId::from_uuid(uuid::Uuid::from_u128(n))
    }

    /// [`on_the_board`]'s labels, with what `tooled`'s calls named.
    fn tooled_on_the_board(tooled: &Tooled) -> Labels {
        let labels = on_the_board();
        Labels {
            tooled: tooled.numbered(labels.repository.as_ref()),
            ..labels
        }
    }

    const THERE_20: &str = "As \u{2007}\u{2007}octo/\u{2060}stats#20 says.";

    fn shown_20(tooled: &Tooled) -> String {
        shown("As #20 says.", tooled_on_the_board(tooled))
    }

    #[test]
    fn a_bare_number_a_tool_call_named_in_another_repository_reads_there_before_the_inspector_lists_it()
     {
        use crate::chat::ToolStatus::{Running, Succeeded, Waiting};
        let mut tooled = Tooled::default();
        let none = snapshot(&[]);
        let viewing = snapshot(&[ran(
            "view",
            "gh pr view 20 -R octo/stats",
            "",
            Running,
            None,
        )]);
        assert!(!tooled.observe(conversation(1), &none, &viewing));
        // One still running, or waiting, says nothing yet.
        assert_eq!(shown_20(&tooled), format!("As {OWN_20} says."));
        let waiting = snapshot(&[ran(
            "view",
            "gh pr view 20 -R octo/stats",
            "",
            Waiting,
            None,
        )]);
        assert!(!tooled.observe(conversation(1), &viewing, &waiting));
        let viewed = snapshot(&[ran(
            "view",
            "gh pr view 20 -R octo/stats",
            "title:\tDrop the author filter",
            Succeeded,
            Some(0),
        )]);
        assert!(tooled.observe(conversation(1), &waiting, &viewed));
        assert_eq!(tooled.revision(), 1);
        assert_eq!(shown_20(&tooled), THERE_20);
        assert!(
            !on_the_board().reads_alike(
                &tooled_on_the_board(&tooled),
                &Named::Reference(Reference {
                    repository: None,
                    number: 20,
                })
            ),
            "so a message showing #20 relabels"
        );
        // What it named stays named once the chat lets the call go, and calls
        // it has read, or that name nothing new, change nothing.
        let later = snapshot(&[succeeded("ls", "ls")]);
        assert!(!tooled.observe(conversation(1), &viewed, &viewed));
        assert!(!tooled.observe(conversation(1), &viewed, &later));
        assert_eq!(tooled.revision(), 1);
        assert_eq!(shown_20(&tooled), THERE_20);
        // Another conversation's calls start afresh.
        assert!(tooled.observe(conversation(2), &later, &later));
        assert_eq!(tooled.revision(), 2);
        assert_eq!(shown_20(&tooled), format!("As {OWN_20} says."));
    }

    #[test]
    fn a_tool_call_only_mentioning_the_chats_own_pull_request_leaves_a_bare_number_elsewhere() {
        let mut tooled = Tooled::default();
        let viewed = [
            succeeded("there", "gh pr view 20 -R octo/stats"),
            succeeded("own", "gh pr view 20 -R acme/widgets"),
        ];
        assert!(tooled.observe(conversation(1), &snapshot(&[]), &snapshot(&viewed)));
        assert_eq!(shown_20(&tooled), THERE_20);
        // Work on the chat's own makes it as likely meant, so neither is
        // shown, whether the call names the repository or only the number.
        for work in [
            "gh pr checkout 20 -R acme/widgets",
            "gh pr merge 20 --squash",
        ] {
            let mut worked = Tooled::default();
            let items = [viewed.as_slice(), &[succeeded("work", work)]].concat();
            assert!(worked.observe(conversation(1), &snapshot(&[]), &snapshot(&items)));
            assert_eq!(shown_20(&worked), "As #20 says.", "{work}");
        }
    }

    #[test]
    fn a_tool_call_is_read_as_the_daemon_reads_it() {
        use crate::chat::ToolStatus::{Failed, Succeeded};
        let ambiguous = |item: Arc<crate::chat::Item>| {
            let mut tooled = Tooled::default();
            let items = [succeeded("there", "gh pr view 20 -R octo/stats"), item];
            tooled.observe(conversation(1), &snapshot(&[]), &snapshot(&items));
            shown_20(&tooled) != THERE_20
        };
        let checkout = "gh pr checkout 20 -R acme/widgets";
        assert!(ambiguous(ran("own", checkout, "", Succeeded, Some(0))));
        // A command that failed did no work, whatever status it ended with.
        assert!(!ambiguous(ran("own", checkout, "", Succeeded, Some(1))));
        assert!(!ambiguous(ran("own", checkout, "", Failed, None)));
        // A read or search names files, not work.
        let mut read = succeeded("read", "gh pr view 20 -R octo/stats");
        if let crate::chat::ItemContent::Command { action, .. } =
            &mut Arc::make_mut(&mut read).content
        {
            *action = crate::chat::CommandAction::Search;
        }
        let mut tooled = Tooled::default();
        assert!(!tooled.observe(conversation(1), &snapshot(&[]), &snapshot(&[read])));
    }

    #[test]
    fn a_call_that_comes_again_in_full_is_read_again() {
        use crate::chat::ToolStatus::Succeeded;
        let mut tooled = Tooled::default();
        let excerpt = snapshot(&[ran("create", "gh pr create --fill", "", Succeeded, Some(0))]);
        assert!(!tooled.observe(conversation(1), &snapshot(&[]), &excerpt));
        let whole = snapshot(&[ran(
            "create",
            "gh pr create --fill",
            "https://github.com/octo/stats/pull/20\n",
            Succeeded,
            Some(0),
        )]);
        assert!(tooled.observe(conversation(1), &excerpt, &whole));
        assert_eq!(shown_20(&tooled), THERE_20);
        // Returning to the excerpt adds no signals and keeps the discovered PR.
        assert!(!tooled.observe(conversation(1), &whole, &excerpt));
        assert_eq!(shown_20(&tooled), THERE_20);
    }

    #[test]
    fn a_replaced_tool_result_of_the_same_length_is_read_again() {
        let result = |output: &str| {
            snapshot(&[Arc::new(crate::chat::Item {
                started_at: None,
                id: "create".into(),
                role: crate::chat::Role::Assistant,
                content: crate::chat::ItemContent::Tool {
                    name: "create_pull_request".into(),
                    input: String::new(),
                    output: output.into(),
                    status: crate::chat::ToolStatus::Succeeded,
                },
                at: None,
            })])
        };
        let first = "https://github.com/octo/stats/pull/20";
        let second = "https://github.com/octo/stats/pull/21";
        assert_eq!(first.len(), second.len());
        let before = result(first);
        let after = result(second);
        let mut tooled = Tooled::default();
        assert!(tooled.observe(conversation(1), &snapshot(&[]), &before));
        assert!(tooled.observe(conversation(1), &before, &after));
        let stats =
            Repository::of(&GitHubRepoKey::new("github.com", None, "octo", "stats").unwrap());
        assert_eq!(tooled.numbered.get(20), std::slice::from_ref(&stats));
        assert_eq!(tooled.numbered.get(21), &[stats]);
        assert_eq!(tooled.revision(), 2);
    }

    #[test]
    fn paging_bounds_memoized_rows_and_keeps_the_pull_requests_they_named() {
        let mut tooled = Tooled::default();
        let named = succeeded("view", "gh pr view 20 -R octo/stats");
        let first = Arc::downgrade(&named);
        let mut previous = snapshot(&[named]);
        assert!(tooled.observe(conversation(1), &snapshot(&[]), &previous));

        const PAGE_ROWS: usize = 128;
        for page in 0..(2 * TOOL_SCAN_CACHE_ROWS / PAGE_ROWS) {
            let items = (0..PAGE_ROWS)
                .map(|row| succeeded(&format!("{page}:{row}"), "ls"))
                .collect::<Vec<_>>();
            let next = snapshot(&items);
            assert!(!tooled.observe(conversation(1), &previous, &next));
            assert!(tooled.read.len() <= TOOL_SCAN_CACHE_ROWS);
            assert_eq!(tooled.read.len(), tooled.read_order.len());
            previous = next;
            assert!(first.upgrade().is_none());
        }

        assert!(!tooled.read.contains(&(first.as_ptr() as usize)));
        let revisited = snapshot(&[succeeded("view", "gh pr view 20 -R octo/stats")]);
        assert!(!tooled.observe(conversation(1), &previous, &revisited));
        assert_eq!(tooled.revision(), 1);
        assert_eq!(shown_20(&tooled), THERE_20);
    }

    #[test]
    fn an_agents_tool_calls_name_what_the_conversations_bare_numbers_mean() {
        let agent = |items: &[Arc<crate::chat::Item>]| crate::chat::Subagent {
            id: "explore".into(),
            kind: "Explore".into(),
            description: String::new(),
            status: crate::chat::ToolStatus::Running,
            model: None,
            waiting: false,
            detail: String::new(),
            background: false,
            items: items.to_vec(),
        };
        let mut tooled = Tooled::default();
        let mut exploring = snapshot(&[]);
        exploring.subagents = vec![agent(&[])];
        assert!(!tooled.observe(conversation(1), &snapshot(&[]), &exploring));
        let mut explored = snapshot(&[]);
        explored.subagents = vec![agent(&[succeeded("view", "gh pr view 20 -R octo/stats")])];
        assert!(tooled.observe(conversation(1), &exploring, &explored));
        assert_eq!(shown_20(&tooled), THERE_20);
    }

    #[test]
    fn a_bare_number_named_in_several_repositories_stays_as_written() {
        let labels = on_the_board;
        for source in [
            "octo/stats#20 and Acme/Widgets#20 differ; #20 is the one.",
            "octo/stats#20 and acme/tools#20 differ; #20 is the one.",
            // Two other repositories, neither naming this number.
            "octo/stats#5 and acme/tools#6 differ; #20 is the one.",
            // The chat's repository and another, neither naming this number.
            "octo/stats#5 and Acme/Widgets#6 differ; #20 is the one.",
        ] {
            let plain = shown(source, labels());
            assert!(plain.ends_with("; #20 is the one."), "{source}: {plain}");
        }
        // The conversation named the number in two other repositories.
        let mut list = fixture_list();
        for (owner, name) in [("octo", "stats"), ("octo", "graphs")] {
            list.pull_requests.push(row(
                owner,
                name,
                20,
                Some(("Another twenty", PullRequestState::Open, false)),
            ));
        }
        assert_eq!(shown("As #20 says.", fixture::of(&list)), "As #20 says.");
    }

    #[test]
    fn a_scope_counts_only_what_has_ended_while_the_message_grows() {
        let scope = |text: &str, growing: bool| {
            let scope = Scope::of(text, growing);
            (scope.repositories.len(), scope.numbered.len())
        };
        assert_eq!(scope("#1 and octo/stats#2", true), (0, 0));
        assert_eq!(scope("#1 and octo/stats#2", false), (1, 1));
        assert_eq!(scope("#1 and octo/stats#2 ", true), (1, 1));
        assert_eq!(
            scope("#1, https://github.com/octo/stats/pull/3", true),
            (0, 0)
        );
        assert_eq!(
            scope("#1, https://github.com/octo/stats/pull/3.", true),
            (1, 1)
        );
        assert_eq!(scope("#1, `gh pr view 3 -R octo/stats`", true), (1, 0));
        assert_eq!(scope("#1, `gh pr view 3 --repo=octo/stats`", false), (1, 0));
        assert_eq!(
            scope("#1, `gh pr view 3 -R github.com/octo/stats`", false),
            (1, 0)
        );
        // Nothing reads by a scope without a `#`.
        assert_eq!(
            scope("octo/stats https://github.com/octo/stats/pull/3", false),
            (0, 0)
        );
    }

    #[test]
    fn a_message_that_goes_on_to_name_another_repository_is_parsed_again() {
        let labels = Arc::new(with_elsewhere(None));
        let start = "#20 retries.\n\n";
        let mut content = super::super::markdown::Content::parse_scoped(
            start,
            labels.clone(),
            Arc::new(Scope::of(start, true)),
        );
        assert!(!content.rescope(start, true));
        let body = format!("{start}octo/stats#5 led to it. ");
        assert!(
            content.rescope(&body, true),
            "#20 no longer means the chat's own"
        );
        // Naming the chat's own repository changes nothing it shows.
        let mut content = super::super::markdown::Content::parse_scoped(
            start,
            labels,
            Arc::new(Scope::of(start, true)),
        );
        assert!(!content.rescope(&format!("{start}Acme/Widgets#21 too. "), true));
    }

    #[test]
    fn a_growing_message_reads_its_scope_again_only_when_it_may_have_changed() {
        let labels = Arc::new(with_elsewhere(None));
        let mut body = String::from("#20 retries, and");
        let scope = Arc::new(Scope::of(&body, true));
        let mut content = super::super::markdown::Content::parse_scoped(&body, labels, scope);
        assert!(!content.rescope(&body, true));
        // Words that cannot name a repository leave the scope as it was.
        for word in [" then", " it", " stops"] {
            body.push_str(word);
            assert!(!content.rescope(&body, true));
        }
        assert!(content.scope().repositories.is_empty());
        // A name split across appends counts once it has ended.
        body.push_str(" octo/st");
        assert!(!content.rescope(&body, true));
        body.push_str("ats#5");
        assert!(!content.rescope(&body, true), "not ended yet");
        body.push_str(" led to it.");
        assert!(content.rescope(&body, true));
        assert_eq!(content.scope().repositories.len(), 1);
        // Pathological lines of flags cost a bounded look back each.
        let flags = "x -R a/b repos/a/b ".repeat(20_000) + "#1";
        assert!(Scope::of(&flags, false).repositories.is_empty());
    }

    #[test]
    fn streaming_in_an_open_fence_keeps_the_count_and_reads_repository_hints() {
        let mut body = String::from("Root cause #1.\n\n```sh\n");
        let mut content = super::super::markdown::Content::parse_labelled(&body, Arc::default());
        assert!(!content.rescope(&body, true));

        let inside = "#2 is a comment\n# octo/stats#20 is the upstream PR\n";
        body.push_str(inside);
        assert!(!content.rescope(&body, true));
        assert_eq!(content.scope().counted, 0);
        assert_eq!(content.scope().numbering(20).count(), 1);
        content.push_str(inside);

        body.push_str("```\n\nRoot cause #2.");
        assert!(!content.rescope(&body, true));
        assert_eq!(content.scope().counted, 2);
    }

    #[test]
    fn a_bare_number_relabels_when_what_it_may_mean_elsewhere_changes() {
        let bare = Named::Reference(Reference {
            repository: None,
            number: 20,
        });
        let unnamed = fixture();
        let named_there = with_elsewhere(Some(None));
        let known_there = with_elsewhere(Some(Some("Drop the author filter")));
        assert!(!unnamed.reads_alike(&named_there, &bare));
        assert!(!named_there.reads_alike(&known_there, &bare));
        assert!(known_there.reads_alike(&known_there, &bare));
        // What the message names it in, its links name too.
        assert!(
            named("https://github.com/octo/stats/pull/20 led to #20.").contains(&Named::Reference(
                Reference {
                    repository: Some(("octo".into(), "stats".into())),
                    number: 20,
                }
            ))
        );
        // Find reads it as shown.
        assert_eq!(
            rendition("As #20 says.", &known_there).as_deref(),
            Some("As octo/stats#20 says.")
        );
        assert_eq!(
            rendition("octo/stats#5, then #20.", &unnamed).as_deref(),
            None
        );
    }

    #[test]
    fn a_reference_keeps_the_authors_words_and_tips_its_title() {
        for source in [
            "#20: Retry stalled daemon handshakes, landed.",
            "See #20 (retry stalled daemon handshakes).",
            "#20 retries now.",
            "**Root cause #20 (offline coverage):** it drops rows.",
        ] {
            let text = paragraph(source);
            let plain = text.plain();
            assert!(!plain.contains('\u{a0}'), "{source}: {plain:?}");
            assert_eq!(
                plain.matches("Retry stalled").count(),
                source.matches("Retry stalled").count()
            );
            let inlines = text.inlines().unwrap();
            // The tip names it in full.
            assert_eq!(
                inlines.tip(inlines.glyphs[0].0).unwrap().text(),
                format!("#20 Retry stalled daemon handshakes\nOpen · {OPEN}")
            );
            assert_eq!(copied(&text, 0..plain.len()), source.replace("**", ""));
        }
    }

    #[test]
    fn a_count_of_the_messages_own_points_stays_as_written() {
        let mut list = fixture_list();
        for number in 1..=3 {
            list.pull_requests.push(row(
                "acme",
                "widgets",
                number,
                Some(("Early work", PullRequestState::Merged, false)),
            ));
        }
        let labels = || fixture::of(&list);
        // The `#1`, `#2`, `#3` that number a reply's points, wherever its
        // paragraphs put them, name none of the repository's first pull
        // requests; a number past the count, or one in a repository, still does.
        let source = "**Root cause #2 (calibration):** mixing drops it.\n\n\
            **Root cause #1 (coverage bias):** see #20 and acme/widgets#21.\n\n\
            **Root cause #3 (swap guard):** fine.";
        let content = super::super::markdown::Content::parse_labelled(source, Arc::new(labels()));
        let paragraphs = content
            .items()
            .iter()
            .map(|item| match item {
                super::super::markdown::Item::Paragraph(text) => text.plain().to_string(),
                _ => panic!("paragraphs"),
            })
            .collect::<Vec<_>>();
        assert_eq!(
            paragraphs,
            [
                "Root cause #2 (calibration): mixing drops it.",
                "Root cause #1 (coverage bias): see \u{2007}\u{2007}#20 and \u{2007}\u{2007}acme/\u{2060}widgets#21.",
                "Root cause #3 (swap guard): fine.",
            ]
        );
        assert_eq!(rendition(source, &labels()), None);
        // A `#2` with no `#1` before it in the count is a pull request.
        assert_eq!(
            &*shown("Fixed by #2 and #3.", labels()),
            "Fixed by \u{2007}\u{2007}#2 and \u{2007}\u{2007}#3."
        );
        // A rank is a count's start.
        assert_eq!(
            &*shown("The #1 risk is #2.", labels()),
            "The #1 risk is #2."
        );
        // A `#1` alone may be the first pull request.
        assert_eq!(
            &*shown("Merged #1, then #3.", labels()),
            "Merged \u{2007}\u{2007}#1, then \u{2007}\u{2007}#3."
        );
        // A number the message names with its address is that pull request.
        assert_eq!(
            &*shown(
                "Root cause #1 and #2 (https://github.com/acme/widgets/pull/2).",
                labels()
            ),
            "Root cause #1 and \u{2007}\u{2007}#2."
        );
        // While a reply streams, a `#2` that may yet grow counts already.
        assert_eq!(Scope::of("Root cause #1, then #2", true).counted, 2);
        assert_eq!(Scope::of("Root cause #1, then #23", true).counted, 0);
        assert_eq!(
            &*shown("Merged PRs #1 and #2; use `#3` as a placeholder.", labels()),
            "Merged PRs \u{2007}\u{2007}#1 and \u{2007}\u{2007}#2; use #3 as a placeholder."
        );
        assert_eq!(
            &*shown("See #1; format this as `#2`.", labels()),
            "See \u{2007}\u{2007}#1; format this as #2."
        );
        assert_eq!(
            &*shown("See #1 and [step #2](https://example.com).", labels()),
            "See \u{2007}\u{2007}#1 and step #2."
        );
        let start = "See #1.\n\nUse `#2 as a placeholder in this example";
        let mut content =
            super::super::markdown::Content::parse_labelled(start, Arc::new(labels()));
        assert!(!content.rescope(start, true));
        assert!(content.rescope(&format!("{start}`."), true));
    }

    #[test]
    fn a_pull_request_named_twice_in_a_row_reads_once() {
        // The first naming says how the label reads.
        let titled = fixture().label(&key(OPEN), ReferenceKind::PullRequest).text;
        for (before, twice, after, label) in [
            (
                "I opened PR ",
                format!("#20 ({OPEN})"),
                " for review.",
                "#20",
            ),
            ("See ", format!("{OPEN} (#20)"), ".", &*titled),
            (
                "See ",
                format!("acme/widgets#20 ({OPEN})"),
                ".",
                "acme/widgets#20",
            ),
        ] {
            let source = format!("{before}{twice}{after}");
            let text = paragraph(&source);
            assert_eq!(
                &*text.plain(),
                format!(
                    "{before}{GLYPH_SPACE}{}{after}",
                    label.replace('/', "/\u{2060}")
                ),
                "{source}"
            );
            assert_eq!(copied(&text, 0..text.plain().len()), source);
            assert_eq!(
                rendition(&source, &fixture()),
                Some(format!("{before}{label}{after}")),
                "{source}"
            );
        }
        // Another pull request, or words between, are the sentence's own.
        for source in [
            format!("#21 ({OPEN})"),
            format!("#20 (see {OPEN})"),
            format!("#20 ({OPEN} and more)"),
            format!("#20, and {OPEN}"),
            // So are other punctuation, lines and styles.
            format!("#20: {OPEN}"),
            format!("#20 {OPEN}"),
            format!("#20  \n({OPEN})"),
            format!("~~#20~~ ({OPEN})"),
            format!("**#20** ({OPEN})"),
        ] {
            let text = paragraph(&source);
            assert_eq!(text.inlines().unwrap().glyphs.len(), 2, "{source}");
            // Copying leaves out markup that is not shown.
            let written = source
                .replace("  \n", "\n")
                .replace("~~", "")
                .replace("**", "");
            assert_eq!(copied(&text, 0..text.plain().len()), written);
        }
    }

    #[test]
    fn a_pull_request_named_again_past_a_wrapped_line_reads_once() {
        let source = format!("See #20\n({OPEN}).");
        let label = "#20";
        assert_eq!(
            &*paragraph(&source).plain(),
            format!("See {GLYPH_SPACE}{label}.")
        );
        assert_eq!(
            rendition(&source, &fixture()),
            Some(format!("See {label}."))
        );
    }

    #[test]
    fn a_reference_in_a_heading_reads_as_a_link_in_one_does() {
        let content = super::super::markdown::Content::parse_labelled(
            "## Follow-up to #20",
            Arc::new(fixture()),
        );
        let [super::super::markdown::Item::Heading(_, text)] = content.items() else {
            panic!("one heading");
        };
        assert!(
            text.plain().ends_with("\u{2007}\u{2007}#20"),
            "{:?}",
            text.plain()
        );
    }

    /// Every reference in a run of them links, however it is joined to its
    /// neighbours: a list item's opening `#N:`, commas, `and`, parentheses
    /// and emphasis, once the window knows each pull request.
    #[test]
    fn every_reference_in_a_list_of_runs_links() {
        let numbers = [
            9936, 12099, 13089, 13738, 13862, 14425, 14563, 14916, 14918, 15124, 15637, 16001,
            16002, 16003, 16004,
        ];
        let mut list = fixture_list();
        list.pull_requests = numbers
            .iter()
            .map(|&number| {
                row(
                    "acme",
                    "widgets",
                    number,
                    Some(("A pull request", PullRequestState::Open, false)),
                )
            })
            .collect();
        let content = super::super::markdown::Content::parse_labelled(
            "**5. Candidates to close or retire**\n\
             - #13089: it's stacked on `mbx/pr-09-session-import`, whose PR (#9936) was closed, so it's orphaned.\n\
             - #12099, #13738, #13862, #14425, #14563, #15124 and #15637 are old, conflicting and unreviewed.\n\
             - #14916 and #14918 (the post-quantum PRs) carry `keep-rebased`.\n\
             - **#16001**: then #16002 or #16003; also #16004.",
            Arc::new(fixture::of(&list)),
        );
        let [_, super::super::markdown::Item::List { bullets, .. }] = content.items() else {
            panic!("a paragraph and a list: {:?}", content.items().len());
        };
        let style = crate::design::markdown_settings(
            &cosmic::Theme::dark(),
            crate::design::TEXT_TRANSCRIPT,
        )
        .style;
        let mut linked = Vec::new();
        for bullet in bullets {
            let super::super::markdown::Bullet::Point { items } = bullet else {
                panic!("a bullet point");
            };
            let [super::super::markdown::Item::Paragraph(text)] = items.as_slice() else {
                panic!("one paragraph per bullet");
            };
            let mut shown = std::collections::BTreeMap::<u64, String>::new();
            for span in text.spans(style).iter() {
                if let Some(link) = span.link.as_deref() {
                    let number = link.rsplit('/').next().unwrap().parse().unwrap();
                    shown.entry(number).or_default().push_str(&span.text);
                }
            }
            for (number, text) in shown {
                // The glyph's room, then the number as written.
                assert_eq!(text, format!("{GLYPH_SPACE}#{number}"));
                linked.push(number);
            }
        }
        linked.sort_unstable();
        assert_eq!(linked, numbers);
    }

    #[test]
    fn a_reference_in_a_table_cell_or_emphasis_reads_as_its_label() {
        let content = super::super::markdown::Content::parse_labelled(
            "| Area | Status |\n| --- | --- |\n| Brokers | #20, with 6 brokers in beta. |",
            Arc::new(fixture()),
        );
        let [super::super::markdown::Item::Table { rows, .. }] = content.items() else {
            panic!("one table");
        };
        let [super::super::markdown::Item::Paragraph(cell)] = rows[0].cells[1].as_slice() else {
            panic!("a paragraph cell");
        };
        assert_eq!(
            &*cell.plain(),
            "\u{2007}\u{2007}#20, with 6 brokers in beta."
        );
        let text = paragraph("Merged in **#21**.");
        assert_eq!(&*text.plain(), "Merged in \u{2007}\u{2007}#21.");
    }

    #[test]
    fn a_reference_in_code_a_link_or_an_unknown_repository_stays_as_written() {
        for source in [
            "Run `git log --grep #20`.",
            "[see #20](https://example.com/notes)",
            "[#20](https://example.com/notes)",
            "Not #20abc or abc#20.",
            "See https://example.com/docs#20 there.",
        ] {
            let text = paragraph(source);
            assert!(!text.plain().contains(GLYPH_SPACE), "{source}");
            assert!(!text.plain().contains("Retry"), "{source}");
        }
        // Before the chat's repository is known, a bare number names nothing.
        let content =
            super::super::markdown::Content::parse_labelled("Fixed by #20.", Arc::default());
        let [super::super::markdown::Item::Paragraph(text)] = content.items() else {
            panic!("one paragraph");
        };
        assert_eq!(&*text.plain(), "Fixed by #20.");
        assert!(text.inlines().is_none());
        // A code block is the author's literal text.
        let content = super::super::markdown::Content::parse_labelled(
            "```\nFixed by #20\n```",
            Arc::new(fixture()),
        );
        let [super::super::markdown::Item::CodeBlock { .. }] = content.items() else {
            panic!("one code block: {:?}", content.items().len());
        };
    }

    #[test]
    fn a_message_names_every_number_it_might_mean() {
        let reference = |repository: Option<(&str, &str)>, number| {
            Named::Reference(Reference {
                repository: repository.map(|(owner, name)| (owner.into(), name.into())),
                number,
            })
        };
        // A bare number names too what it may mean in a repository the
        // message names it in.
        let tools = Some(("acme", "tools"));
        assert_eq!(
            named("Fixed #20 and acme/tools#4 in `#7`; see #20 again, ##8 and #20abc."),
            [
                reference(None, 20),
                reference(tools, 4),
                reference(None, 4),
                reference(None, 7),
                reference(None, 8),
            ]
        );
        assert!(named("## Heading\n\nNo numbers, #only words.").is_empty());
        // An escape the source holds and the text shown does not.
        assert!(
            named("Fixed in acme/my\\_repo#4.").contains(&Named::Reference(Reference {
                repository: Some(("acme".into(), "my_repo".into())),
                number: 4
            }))
        );
    }

    #[test]
    fn a_reference_relabels_when_its_pull_requests_address_changes() {
        let reference = Named::Reference(Reference {
            repository: None,
            number: 20,
        });
        let list = fixture_list();
        let mut moved = fixture_list();
        moved.pull_requests[0].pull_request.as_mut().unwrap().url =
            "https://github.com/ACME/Widgets/pull/20".into();
        assert!(!fixture::of(&list).reads_alike(&fixture::of(&moved), &reference));
        assert!(fixture::of(&list).reads_alike(&fixture::of(&list), &reference));
    }

    #[test]
    fn a_reference_relabels_when_its_pull_request_or_repository_becomes_known() {
        let reference = |number| {
            Named::Reference(Reference {
                repository: None,
                number,
            })
        };
        let qualified = |number| {
            Named::Reference(Reference {
                repository: Some(("acme".into(), "tools".into())),
                number,
            })
        };
        let mut list = fixture_list();
        let without = fixture::of(&list);
        list.pull_requests.push(row(
            "acme",
            "widgets",
            99,
            Some(("Count brokers", PullRequestState::Open, false)),
        ));
        let with = fixture::of(&list);
        assert!(!without.reads_alike(&with, &reference(99)), "now known");
        assert!(without.reads_alike(&with, &reference(20)), "unchanged");
        assert!(
            without.reads_alike(&with, &reference(77)),
            "known to neither"
        );
        assert!(without.reads_alike(&with, &qualified(4)), "unchanged");
        // Without a repository a bare number means nothing, so learning the
        // chat's repository relabels a known one and no other.
        let unplaced = Labels::default();
        assert!(!unplaced.reads_alike(&with, &reference(20)));
        assert!(unplaced.reads_alike(&with, &reference(77)));
        assert!(!unplaced.reads_alike(&with, &qualified(4)));
        assert!(unplaced.reads_alike(&with, &qualified(5)));
    }

    #[test]
    fn find_keeps_references_as_written_and_matches_expanded_addresses() {
        let labels = fixture();
        for source in [
            REFERENCES,
            "Merged in **acme/widgets#21**.",
            "Run `git log --grep #20`.",
            "Not #20abc or abc#20.",
            "Unknown #30.",
            "## Heading",
            "See [PR #20](https://example.com/notes).",
            "See \\#20 and acme/widgets#21.",
        ] {
            assert_eq!(rendition(source, &labels), None, "{source}");
        }
        assert_eq!(rendition("Fixed by #20.", &Labels::default()), None);
        assert_eq!(
            rendition(OPEN, &labels).as_deref(),
            Some("#20\u{a0}Retry stalled daemon handshakes")
        );
        // An `owner/repo` holding an `h`, which an address would start with.
        let mut list = fixture_list();
        list.pull_requests.push(row(
            "hashi",
            "hub",
            3,
            Some(("Hub sync", PullRequestState::Open, false)),
        ));
        assert_eq!(rendition("See hashi/hub#3.", &fixture::of(&list)), None);
    }
}
