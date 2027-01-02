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
//! An agent also names pull requests by number, as `#20` or `acme/tools#20`,
//! the way GitHub's own text does. Such a reference, a whole token in a
//! message's prose, opens a pull request the window knows by that number in
//! the chat's repository, or in the one it names, and shows its state glyph,
//! but keeps its words: the number is part of the author's sentence, as on
//! GitHub, and the title is in its tip. Issues and pull requests share their
//! numbers, so a known pull request is the only thing the reference can mean.
//! GitHub gives the numbers out in order, so one the window does not know, but
//! no later than the newest pull request a project lists there, was given out
//! too. It links, without a glyph, to its issue address, which GitHub sends on
//! to the pull request when it is one, and nothing is asked to find out which.
//! A bare number below 100 is as likely a step or an option, so it links only
//! when known. Any other number stays as written. A reference in code, or in a
//! link's own words, is the author's literal text, and so is a count: a bare
//! `#1` and `#2`, and the `#3` … that follow them, number the message's own
//! points (see [`Scope::counts`]). Copy gives back the reference as written.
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
pub use crate::pull_request_signals::scope::{IncrementalScope, Reference, Scope};
use crate::pull_request_signals::scope::{
    QUALIFIER_BYTES, Qualifier, qualifier, qualifier_floor, references_within,
};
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
    cell::Cell,
    collections::{HashMap, HashSet, VecDeque},
    ops::Range,
    sync::{Arc, Weak},
};

thread_local! {
    static TOOLED_REVISION: Cell<u64> = const { Cell::new(0) };
    static INSPECTED_REVISION: Cell<u64> = const { Cell::new(0) };
}

fn bump_tooled_revision() {
    TOOLED_REVISION.with(|rev| rev.set(rev.get().wrapping_add(1)));
}

fn bump_inspected_revision() {
    INSPECTED_REVISION.with(|rev| rev.set(rev.get().wrapping_add(1)));
}
use crate::chat::find::WORD_JOINER;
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
    /// The newest pull request each repository's projects list.
    newest: Arc<Newest>,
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

/// The newest pull request listed in each repository. Every number up to it
/// has been given out, nearly always to an issue or a pull request.
#[derive(Debug, Default, PartialEq, Eq)]
struct Newest(HashMap<Repository, PullRequestKey>);

impl Newest {
    fn listed(facts: &[Arc<Facts>]) -> Self {
        let mut newest = HashMap::<Repository, PullRequestKey>::new();
        for (id, fact) in facts.iter().flat_map(|facts| &facts.0) {
            if newest
                .get(&id.repository)
                .is_none_or(|known| known.number < id.number)
                && let Some((key, _)) = addressed(&fact.address)
            {
                newest.insert(id.repository.clone(), key);
            }
        }
        Self(newest)
    }

    /// The issue or pull request `id` is, when its number was given out.
    fn issued(&self, id: &Id) -> Option<PullRequestKey> {
        let newest = self.0.get(&id.repository)?;
        (1..=newest.number)
            .contains(&id.number)
            .then(|| PullRequestKey {
                repository: newest.repository.clone(),
                number: id.number,
            })
    }
}

/// Each number a conversation names a pull request by, with the
/// repositories it names it in.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Numbered(HashMap<u64, Box<[Repository]>>);

impl Numbered {
    fn of_conversation(list: &ConversationPullRequests) -> Self {
        let own = list.repository.as_ref().map(Repository::of);
        let in_own = |repository: &GitHubRepoKey| own.as_ref() == Some(&Repository::of(repository));
        let (agents, chats): (Vec<_>, Vec<_>) = (list.pull_requests.iter())
            .partition(|row| row.by_subagent && row.relation.worked_on());
        let mut numbered = Self::default();
        // The numbers listed as the chat's own, and those of its work in
        // another repository.
        let mut used = HashSet::new();
        let mut elsewhere = HashSet::new();
        for row in chats {
            let here = in_own(&row.repository);
            used.insert(row.number);
            if row.relation.worked_on() && !here {
                elsewhere.insert(row.number);
            }
            // The daemon lists a bare `#N` in prose as the chat's own where
            // nothing the chat wrote points elsewhere, so one only mentioned
            // there is what `#N` means by default and says nothing more about
            // it.
            if row.relation.worked_on() || !here {
                numbered.name(Repository::of(&row.repository), row.number);
            }
        }
        // An issue is only ever mentioned, so only one in another repository
        // says more of what `#N` means.
        for issue in &list.issues {
            used.insert(issue.number);
            if !in_own(&issue.repository) {
                numbered.name(Repository::of(&issue.repository), issue.number);
            }
        }
        // The chat need never have named its agents' pull requests, so one
        // elsewhere takes no number the chat uses itself. One in the chat's
        // own repository is what `#N` means by default, so it gives way only
        // to the chat's work elsewhere, not to a mention.
        for row in agents {
            let taken = if in_own(&row.repository) {
                &elsewhere
            } else {
                &used
            };
            if !taken.contains(&row.number) {
                numbered.name(Repository::of(&row.repository), row.number);
            }
        }
        numbered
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

/// The least bare number linked without a source that knows it. Prose counts
/// options, steps and priorities by smaller ones, as in "option #2".
const UNCONFIRMED_NUMBER: u64 = 100;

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
            bump_tooled_revision();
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

    /// Monotonic counter incremented whenever any [`Tooled`] instance changes
    /// its [`Self::revision`], letting update postludes skip scanning all chats
    /// when no tool-named pull requests moved.
    pub fn global_revision() -> u64 {
        TOOLED_REVISION.with(Cell::get)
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
                        fact.display(
                            link.relation,
                            link.by_agent,
                            conversation_read_at(row),
                            conversation_evidence_at(row),
                            now,
                        ),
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
    /// states and evidence that still hold at `now`.
    fn of_project(project: &SidebarProject, polled_at: Option<u64>, now: u64) -> Self {
        Self(
            project
                .display_pull_requests()
                .iter()
                .filter_map(|row| {
                    let key = PullRequestKey::from_url(row.url.as_str()).ok()?;
                    let state_holds = Holds::at(now, row.state_confirmed_at(polled_at));
                    let checks_holds = Holds::at(now, row.checks_confirmed_at(polled_at));
                    Some((
                        Id::of(&key),
                        Fact {
                            title: displayable(&row.title),
                            glyph: row
                                .state
                                .filter(|state| state_holds.shows(*state))
                                .map(ReferenceState::PullRequest),
                            kind: ReferenceKind::PullRequest,
                            address: Arc::from(row.url.as_str()),
                            details: card::Details::of_project(row, checks_holds),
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
    by_agent: bool,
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
    changed_files: Option<u64>,
}

impl<'a> ConversationLink<'a> {
    fn of(row: &'a ConversationPullRequest) -> Self {
        Self {
            repository: &row.repository,
            number: row.number,
            relation: row.relation,
            by_agent: row.by_subagent,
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
                    changed_files: row.changed_files,
                }),
        }
    }
}

impl ConversationFact<'_> {
    fn display(
        self,
        relation: Relation,
        by_agent: bool,
        state_read_at: Option<u64>,
        evidence_read_at: Option<u64>,
        now: u64,
    ) -> Fact {
        let state_holds = holds_until(self.state, state_read_at) > now;
        let evidence_holds = state_holds && holds_until(self.state, evidence_read_at) > now;
        let checks = evidence_holds
            .then(|| {
                self.counts.map(|counts| Checks::Counted {
                    counts,
                    failing: self.failing.map(|(name, url)| FailingCheck {
                        name: name.into(),
                        url: url.map(str::to_owned),
                    }),
                })
            })
            .flatten();
        let review = self.review.filter(|_| evidence_holds);
        let read_at = if checks.is_some() || review.is_some() {
            evidence_read_at.or(state_read_at)
        } else {
            state_read_at
        };
        Fact {
            title: displayable(self.title),
            address: Arc::from(self.address),
            glyph: state_holds.then_some(ReferenceState::PullRequest(self.state)),
            kind: ReferenceKind::PullRequest,
            details: card::Details {
                updated_at: card::timestamp(self.updated_at),
                checks,
                review,
                size: self.diff.map(|diff| Size {
                    additions: diff.additions,
                    deletions: diff.deletions,
                    files: self.changed_files,
                }),
                relation: Some(relation).filter(|relation| relation.worked_on()),
                by_agent,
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
        && (held.relation, held.by_agent) == (listed.relation, listed.by_agent)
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

/// When a conversation's list last confirmed what it says of `row`'s state.
pub fn conversation_read_at(row: &ConversationPullRequest) -> Option<u64> {
    let pull_request = row.pull_request.as_ref()?;
    // A listing GitHub says is unchanged is confirmed later than it was read.
    (pull_request.read.map(|read| read.at_unix_ms)).max(row.observed_at_unix_ms)
}

/// When the checks and review carried by `row` were last confirmed.
pub fn conversation_evidence_at(row: &ConversationPullRequest) -> Option<u64> {
    row.observed_at_unix_ms
        .or_else(|| row.pull_request.as_ref()?.read.map(|read| read.at_unix_ms))
}

/// The window's index of what its projects list of pull requests, which every
/// chat labels its links from. A project's part is rebuilt only when its list
/// or repository changes, which comparing a revision per project detects.
#[derive(Debug, Default)]
pub struct Board {
    projects: Vec<Listed>,
    /// Each project's facts in sidebar order, shared by every chat's labels.
    facts: Arc<[Arc<Facts>]>,
    /// The newest of them in each repository.
    newest: Arc<Newest>,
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
    polled: Option<u64>,
    checked_at: u64,
    lapses_at: Option<u64>,
    facts: Arc<Facts>,
}

fn project_lapses_at(project: &SidebarProject, polled: Option<u64>, now: u64) -> Option<u64> {
    let mut lapse = Holds::next_lapse(now, polled);
    for row in project.display_pull_requests() {
        let state_at = row.state_confirmed_at(polled);
        let checks_at = row.checks_confirmed_at(polled);
        let next_for = |at: Option<u64>| match row.state {
            Some(state) => {
                let until = state.holds_until(at);
                (until > now && until != u64::MAX).then_some(until)
            }
            None => Holds::next_lapse(now, at),
        };
        if let Some(at) = next_for(state_at) {
            lapse = Some(lapse.map_or(at, |soonest| soonest.min(at)));
        }
        if !row.is_terminal()
            && (row.checks != crate::sidebar::CheckStatus::Unknown
                || row.review.is_some()
                || row.merges_cleanly.is_some())
            && let Some(at) = next_for(checks_at)
        {
            lapse = Some(lapse.map_or(at, |soonest| soonest.min(at)));
        }
    }
    lapse
}

impl Board {
    /// Rebuilds the part of the index for each project whose pull requests or
    /// repository changed since it was built, or whose states no longer hold
    /// at `now` given each pull request's confirmation and the project's last
    /// poll, and reports whether anything the index says did.
    pub fn refresh<'a>(
        &mut self,
        projects: &[SidebarProject],
        repository: impl Fn(ProjectId) -> Option<&'a GitHubRepoKey>,
        polled_at: impl Fn(ProjectId) -> Option<u64>,
        now: u64,
    ) -> bool {
        let mut polled_changed = self.polled.len() != projects.len();
        let mut lapses_at = None::<u64>;
        let mut all_current = self.projects.len() == projects.len();
        for (index, project) in projects.iter().enumerate() {
            let polled = polled_at(project.id);
            if !polled_changed && self.polled[index] != (project.id, polled) {
                polled_changed = true;
            }
            if all_current {
                let listed = &self.projects[index];
                if listed.project == project.id
                    && listed.revision == project.pull_requests_revision()
                    && listed.key.as_ref() == repository(project.id)
                    && listed.polled == polled
                    && now >= listed.checked_at
                    && listed.lapses_at.is_none_or(|at| now < at)
                {
                    if let Some(at) = listed.lapses_at {
                        lapses_at = Some(lapses_at.map_or(at, |soonest| soonest.min(at)));
                    }
                    continue;
                }
                all_current = false;
            }
        }
        if polled_changed || !all_current {
            self.observe_polls(projects, &repository, &polled_at);
        }
        if all_current {
            self.lapses_at = lapses_at;
            return false;
        }
        let current = |listed: &Listed, project: &SidebarProject, polled: Option<u64>| {
            listed.project == project.id
                && listed.revision == project.pull_requests_revision()
                && listed.key.as_ref() == repository(project.id)
                && listed.polled == polled
                && now >= listed.checked_at
                && listed.lapses_at.is_none_or(|at| now < at)
        };
        let mut previous = std::mem::take(&mut self.projects)
            .into_iter()
            .map(|listed| (listed.project, listed))
            .collect::<HashMap<_, _>>();
        self.projects = projects
            .iter()
            .map(|project| {
                let polled = polled_at(project.id);
                let old = match previous.remove(&project.id) {
                    Some(old) if current(&old, project, polled) => return old,
                    old => old,
                };
                let key = repository(project.id).cloned();
                let facts = Facts::of_project(project, polled, now);
                let project_lapse = project_lapses_at(project, polled, now);
                Listed {
                    project: project.id,
                    revision: project.pull_requests_revision(),
                    repository: key.as_ref().map(Repository::of),
                    key,
                    polled,
                    checked_at: now,
                    lapses_at: project_lapse,
                    facts: match old {
                        Some(old) if *old.facts == facts => old.facts,
                        _ => Arc::new(facts),
                    },
                }
            })
            .collect();
        self.lapses_at = self
            .projects
            .iter()
            .filter_map(|listed| listed.lapses_at)
            .min();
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
        let newest = Newest::listed(&self.facts);
        if *self.newest != newest {
            self.newest = Arc::new(newest);
        }
        self.repositories = self
            .projects
            .iter()
            .map(|listed| (listed.project, listed.repository.clone()))
            .collect();
        self.generation += 1;
        true
    }

    /// Tells the window's cards when each repository was last polled and each
    /// pull request was last confirmed.
    fn observe_polls<'a>(
        &mut self,
        projects: &[SidebarProject],
        repository: &impl Fn(ProjectId) -> Option<&'a GitHubRepoKey>,
        polled_at: &impl Fn(ProjectId) -> Option<u64>,
    ) {
        self.polled = projects
            .iter()
            .map(|project| (project.id, polled_at(project.id)))
            .collect();
        let polled = projects
            .iter()
            .filter_map(|project| {
                Some((
                    Repository::of(repository(project.id)?),
                    polled_at(project.id)?,
                ))
            })
            .collect();
        let mut confirmed = HashMap::<Id, (Option<u64>, Option<u64>)>::new();
        for project in projects {
            let fallback = polled_at(project.id);
            for row in project.display_pull_requests() {
                let Ok(key) = PullRequestKey::from_url(row.url.as_str()) else {
                    continue;
                };
                let state_at = row.state_confirmed_at(fallback);
                let checks_at = row.checks_confirmed_at(fallback);
                confirmed
                    .entry(Id::of(&key))
                    .and_modify(|(existing_state, existing_checks)| {
                        *existing_state = (*existing_state).max(state_at);
                        *existing_checks = (*existing_checks).max(checks_at);
                    })
                    .or_insert((state_at, checks_at));
            }
        }
        self.window.polled(polled, confirmed);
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
            newest: self.newest.clone(),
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
        let next_lapses_at = lapses_at(list, now);
        let lapses_changed = self.lapses_at != next_lapses_at;
        self.lapses_at = next_lapses_at;
        let numbered = Numbered::of_conversation(list);
        if !another
            && self.repository == repository
            && *self.facts == facts
            && *self.numbered == numbered
        {
            if lapses_changed {
                bump_inspected_revision();
            }
            return false;
        }
        self.repository = repository;
        self.facts = Arc::new(facts);
        self.numbered = Arc::new(numbered);
        bump_inspected_revision();
        true
    }

    /// Monotonic counter incremented whenever any [`Inspected`] instance
    /// accepts a different list or lapses.
    pub fn global_revision() -> u64 {
        INSPECTED_REVISION.with(Cell::get)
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
        bump_inspected_revision();
    }
}

/// When the first state or evidence `list` still shows at `now` stops showing.
fn lapses_at(list: &ConversationPullRequests, now: u64) -> Option<u64> {
    let issues = list.issues.iter().map(|issue| {
        holds_until(
            ReferenceState::Issue(issue.state),
            issue.observed_at_unix_ms,
        )
    });
    list.pull_requests
        .iter()
        .flat_map(|row| {
            let Some((state, state_until)) = listed_state(row) else {
                return [None, None];
            };
            let has_evidence = row.pull_request.as_ref().is_some_and(|pr| {
                pr.checks.is_some_and(|counts| counts.outcome().is_some()) || pr.review.is_some()
            });
            let evidence_until =
                has_evidence.then(|| holds_until(state, conversation_evidence_at(row)));
            [Some(state_until), evidence_until]
        })
        .flatten()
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
                    // can link it, so both leave it as written.
                    let known = |labels: &Self, id: Option<Id>| {
                        id.is_some_and(|id| {
                            labels.fact(&id).is_some() || labels.newest.issued(&id).is_some()
                        })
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
        if !Arc::ptr_eq(&self.newest, &other.newest)
            && self.newest.issued(id) != other.newest.issued(id)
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

    /// Whether a source says what `key` is, rather than only that its number
    /// was given out.
    pub(crate) fn knows(&self, key: &PullRequestKey) -> bool {
        self.fact(&Id::of(key)).is_some()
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
    /// address, when the window knows it. Another number its repository has
    /// given out opens at its issue address, which GitHub sends on to a pull
    /// request. Otherwise the reference stays as written.
    pub(crate) fn resolve(
        &self,
        reference: &Reference,
        scope: &Scope,
    ) -> Option<(PullRequestKey, Arc<str>)> {
        let id = self.meant(reference, scope)?;
        let Some(address) = self.fact(&id).map(|fact| fact.address) else {
            if reference.repository.is_none() && id.number < UNCONFIRMED_NUMBER {
                return None;
            }
            let key = self.newest.issued(&id)?;
            let address = key.issue_url();
            return Some((key, Arc::from(address)));
        };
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
    /// One no source knows may be an issue or a pull request.
    pub(crate) fn reference_label(&self, key: &PullRequestKey, written: &str) -> Label {
        self.label_for(key, Some(written), ReferenceKind::Numbered)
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
                let end = labels
                    .knows(&key)
                    .then(|| source_echo(text, range.end, &key, labels, &scope))
                    .flatten()
                    .unwrap_or(range.end);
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
        let scope = Scope::repositories_only(text, false);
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
    committed: usize,
    last_word_has_marker: bool,
    has_hash: bool,
    pr_urls: Vec<PullRequestKey>,
    pr_url_ids: HashSet<Id>,
    issue_urls: Vec<PullRequestKey>,
    issue_url_ids: HashSet<Id>,
    mentions: Vec<Reference>,
    mention_set: HashSet<Reference>,
    scope: IncrementalScope,
    links: Arc<[Named]>,
}

impl NamedLinks {
    /// Reuse the previous names when the append can neither introduce a name
    /// nor extend one. Complete lines are committed incrementally without
    /// running the Markdown prose-count parser.
    pub fn update(&mut self, text: &str) -> Arc<[Named]> {
        self.update_inner(text, None)
    }

    /// Like [`Self::update`], reusing an already-updated [`IncrementalScope`]
    /// from the parser on the same `text` so repository hints are not scanned
    /// twice.
    pub fn update_with_scope(&mut self, text: &str, scope: &mut IncrementalScope) -> Arc<[Named]> {
        self.update_inner(text, Some(scope))
    }

    fn update_inner(
        &mut self,
        text: &str,
        external_scope: Option<&mut IncrementalScope>,
    ) -> Arc<[Named]> {
        if text.len() < self.bytes {
            *self = Self::default();
        }
        let suffix = &text[self.bytes..];
        // A possible reference, URL or repository selector has '#' or '/' in
        // its token. Keep watching the previous token until whitespace closes
        // it, since even plain letters can change an unfinished reference.
        let markers = ['#', '/'];
        if !suffix.is_empty() && (self.last_word_has_marker || suffix.contains(markers)) {
            let new_committed = text[self.committed..]
                .rfind('\n')
                .map_or(self.committed, |nl| self.committed + nl + 1);
            if new_committed > self.committed {
                let newly = &text[self.committed..new_committed];
                for key in crate::pull_request_signals::pull_request_urls(newly) {
                    if self.pr_url_ids.insert(Id::of(&key)) {
                        self.pr_urls.push(key);
                    }
                }
                for key in crate::pull_request_signals::issue_urls(newly) {
                    if self.issue_url_ids.insert(Id::of(&key)) {
                        self.issue_urls.push(key);
                    }
                }
                if newly.contains('#') {
                    self.has_hash = true;
                    for reference in mentions(newly) {
                        if self.mention_set.insert(reference.clone()) {
                            self.mentions.push(reference);
                        }
                    }
                }
                self.committed = new_committed;
            }

            let tail = &text[self.committed..];
            let has_hash = self.has_hash || tail.contains('#');
            let mut next = Vec::with_capacity(self.pr_urls.len() + self.issue_urls.len());
            next.extend(
                self.pr_urls
                    .iter()
                    .cloned()
                    .chain(crate::pull_request_signals::pull_request_urls(tail))
                    .map(Named::Link),
            );
            next.extend(
                self.issue_urls
                    .iter()
                    .cloned()
                    .chain(crate::pull_request_signals::issue_urls(tail))
                    .map(Named::Link),
            );
            if has_hash {
                let scope = match external_scope {
                    Some(tracker) => tracker.repositories_only(text, false),
                    None => self.scope.repositories_only(text, false),
                };
                for reference in self.mentions.iter().cloned().chain(mentions(tail)) {
                    if reference.repository.is_none() && !scope.repositories.is_empty() {
                        next.extend(scope.qualified(reference.number).map(Named::Reference));
                    }
                    next.push(Named::Reference(reference));
                }
            }
            deduplicate(&mut next);
            if next.as_slice() != &*self.links {
                self.links = next.into();
            }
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
                size: None,
                created_at: None,
                mergeable: None,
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
            newest: Arc::default(),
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
mod tests;
