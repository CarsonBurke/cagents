//! What a pull request's hover card says: the facts behind its label.
//!
//! A link's label names a pull request and its state. Hovering it opens a
//! card that answers what the label cannot: whether its checks pass, whether
//! anyone approved it, whether it merges cleanly, how large it is, and where
//! in cagents someone is working on it. Like the label, the card asks nothing
//! of GitHub or the daemon. It reads what the window already holds: the
//! projects' polls, the inspector's list for the conversation, and the
//! sidebar's worktrees, channels and panes.
//!
//! A status shows only while its source still holds, by the rule the label's
//! glyph follows (see [`super::holds_until`]): a check that passed an hour ago
//! may be failing now, so the card leaves it out rather than say it passes.
//! What rarely changes, the author, the branches and the size, shows with
//! when it was read.
//!
//! A chat's prepared messages keep the link tips they were laid out with, and
//! a message is laid out again only when its labels read otherwise. A tip
//! therefore reads the card from the chat's labels as they are when it is
//! hovered, through a [`Live`] handle, and the window's worktrees and polls
//! through [`Shared`], so a card is current without a message being prepared
//! again.

use super::{Glyph, Id, Labels, PullRequestKey, Repository};
use crate::model::{CardId, ChannelId, ProjectId, WorktreeId};
use crate::sidebar::{AttentionSummary, SharedRevisioned, SidebarProject, SidebarPullRequest};
use crate::ui_controls::{ReferenceKind, ReferenceState, WorktreePullRequestState};
use crate::work::{CheckOutcome, Relation, Review};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, Weak};

/// What one source says of a pull request beyond its title and state.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Details {
    pub(crate) author: Option<String>,
    pub(crate) head: Option<String>,
    pub(crate) base: Option<String>,
    pub(crate) updated_at: Option<u64>,
    pub(crate) checks: Option<Checks>,
    pub(crate) review: Option<Review>,
    pub(crate) merges_cleanly: Option<bool>,
    pub(crate) size: Option<Size>,
    /// What the conversation did to it, when it did more than name it,
    pub(crate) relation: Option<Relation>,
    /// and whether only agents of its did that.
    pub(crate) by_agent: bool,
    /// When the source read GitHub, where the source itself says; a
    /// project's poll says it for all its pull requests at once.
    pub(crate) read_at: Option<u64>,
}

impl Details {
    /// What a project's listing says of `row`, keeping its checks, review and
    /// mergeability tied to `checks_holds`.
    pub(crate) fn of_project(
        row: &SidebarPullRequest,
        checks_holds: crate::ui_controls::Holds,
    ) -> Self {
        use crate::sidebar::CheckStatus;
        let named = |text: &str| (!text.is_empty()).then(|| text.to_owned());
        let evidence_shows = row.state.is_none_or(|state| checks_holds.shows(state));
        Self {
            author: row.author.clone(),
            head: named(&row.head_ref),
            base: named(&row.base_ref),
            updated_at: row.updated_at_unix_ms,
            checks: if evidence_shows {
                match row.checks {
                    CheckStatus::Passing => Some(Checks::Verdict(CheckOutcome::Passing)),
                    CheckStatus::Pending => Some(Checks::Verdict(CheckOutcome::Pending)),
                    CheckStatus::Failing => Some(Checks::Verdict(CheckOutcome::Failing)),
                    CheckStatus::Unknown => None,
                }
            } else {
                None
            },
            review: row.review.filter(|_| evidence_shows),
            merges_cleanly: row.merges_cleanly.filter(|_| evidence_shows),
            size: row.size.map(|size| Size {
                additions: size.additions,
                deletions: size.deletions,
                files: size.files,
            }),
            relation: None,
            by_agent: false,
            read_at: None,
        }
    }
}

/// An RFC 3339 time as Unix milliseconds.
pub(super) fn timestamp(text: &str) -> Option<u64> {
    let at = text.parse::<jiff::Timestamp>().ok()?;
    u64::try_from(at.as_millisecond()).ok()
}

/// A pull request's checks, as a source knows them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Checks {
    /// GitHub's verdict over all of them, which is all a project's poll asks
    /// for: naming and counting each would cost the shared account a request
    /// per pull request listed.
    Verdict(CheckOutcome),
    /// How many are in each state, as the inspector's list reads them, and
    /// the failing check when it is the only one.
    Counted {
        counts: crate::work::Checks,
        failing: Option<FailingCheck>,
    },
}

impl Checks {
    /// The state most in need of attention.
    pub fn outcome(&self) -> Option<CheckOutcome> {
        match self {
            Self::Verdict(outcome) => Some(*outcome),
            Self::Counted { counts, .. } => counts.outcome(),
        }
    }
}

/// The one failing check, and its details page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailingCheck {
    pub name: String,
    pub url: Option<String>,
}

/// How much a pull request changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Size {
    pub additions: u64,
    pub deletions: u64,
    /// The files it changes, where the source counted them.
    pub files: Option<u64>,
}

/// Whether a pull request's checks pass, its reviewers approve and it merges
/// cleanly, as far as a source that still holds says.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Status {
    pub checks: Option<Checks>,
    pub review: Option<Review>,
    pub merges_cleanly: Option<bool>,
}

impl Status {
    pub fn is_empty(&self) -> bool {
        self.checks.is_none() && self.review.is_none() && self.merges_cleanly.is_none()
    }
}

/// Everything the window holds of one pull request, for its hover card.
/// Anything it does not hold is `None` rather than guessed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Card {
    /// Whether it is a pull request or an issue.
    pub kind: ReferenceKind,
    /// `owner/name`, as the link's address writes it.
    pub repository: String,
    pub number: u64,
    pub address: String,
    pub title: Option<String>,
    pub state: Glyph,
    pub author: Option<String>,
    pub head: Option<String>,
    pub base: Option<String>,
    /// When GitHub last saw it change.
    pub updated_at: Option<u64>,
    /// Shown only for an open pull request, and only from a source that
    /// still holds.
    pub status: Status,
    pub size: Option<Size>,
    /// When the facts shown were read from GitHub.
    pub read_at: Option<u64>,
    /// What this chat's conversation did to it, beyond naming it,
    pub relation: Option<Relation>,
    /// and whether only agents of its did that.
    pub by_agent: bool,
    /// Where in cagents it is checked out, and who is working there.
    pub places: Arc<[Place]>,
}

/// A worktree with the pull request's branch checked out, and what is open
/// on it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Place {
    pub project: ProjectId,
    pub worktree: WorktreeId,
    pub path: PathBuf,
    /// The worktree as the sidebar names it.
    pub name: String,
    pub channels: Vec<PlaceChannel>,
    pub panes: Vec<PlacePane>,
}

/// A channel working in a [`Place`]'s worktree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaceChannel {
    pub id: ChannelId,
    pub title: String,
    pub attention: AttentionSummary,
    pub chats: usize,
}

/// A conversation or terminal open on a [`Place`]'s worktree outside every
/// channel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlacePane {
    pub card: CardId,
    pub title: String,
    pub attention: AttentionSummary,
    pub terminal: bool,
}

/// What the whole window holds that changes without any chat's labels
/// changing: where each pull request is checked out, and when each
/// repository's poll last read GitHub.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Window {
    work: HashMap<Id, Arc<[Place]>>,
    polled: Vec<(Repository, u64)>,
    /// Per-PR `(state_confirmed_at, checks_confirmed_at)` for rows whose
    /// confirmation timestamps differ from or refine their repository's poll.
    confirmed: HashMap<Id, (Option<u64>, Option<u64>)>,
    /// Which of the window's states this is, for a [`Stamp`].
    generation: u64,
}

impl Window {
    fn polled(&self, repository: &Repository) -> Option<u64> {
        self.polled
            .iter()
            .filter(|(polled, _)| polled == repository)
            .map(|(_, at)| *at)
            .max()
    }

    fn confirmed(&self, id: &Id) -> Option<(Option<u64>, Option<u64>)> {
        self.confirmed.get(id).copied()
    }
}

/// The window's [`Window`], shared by every chat's labels and replaced as the
/// sidebar and the polls change.
#[derive(Clone, Default)]
pub(crate) struct Shared(Arc<Mutex<Arc<Window>>>);

impl Shared {
    pub(crate) fn get(&self) -> Arc<Window> {
        self.0
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone()
    }

    fn set(&self, window: Window) {
        *self.0.lock().unwrap_or_else(|poison| poison.into_inner()) = Arc::new(Window {
            generation: next_generation(),
            ..window
        });
    }

    /// Records when each repository was polled and each listed pull request
    /// was confirmed, unless unchanged.
    pub(crate) fn polled(
        &self,
        polled: Vec<(Repository, u64)>,
        confirmed: HashMap<Id, (Option<u64>, Option<u64>)>,
    ) {
        let current = self.get();
        if current.polled != polled || current.confirmed != confirmed {
            self.set(Window {
                work: current.work.clone(),
                polled,
                confirmed,
                generation: 0,
            });
        }
    }

    /// Indexes where `projects` have each pull request checked out, unless
    /// that is unchanged.
    fn worked(&self, work: HashMap<Id, Arc<[Place]>>) {
        let current = self.get();
        if current.work != work {
            self.set(Window {
                work,
                polled: current.polled.clone(),
                confirmed: current.confirmed.clone(),
                generation: 0,
            });
        }
    }
}

impl std::fmt::Debug for Shared {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_tuple("Shared").finish_non_exhaustive()
    }
}

/// A handle changes how no link reads, so labels that differ only in their
/// handles read alike, and a chat keeps the labels it has.
impl PartialEq for Shared {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Eq for Shared {}

/// Where the sidebar's projects have each pull request checked out.
#[derive(Debug, Default)]
pub(crate) struct WorkIndex {
    /// The projects' revision the index was built from.
    revision: Option<u64>,
    /// Per-project worktree revision and indices of worktrees carrying a pull
    /// request, so channel-only status updates skip scanning thousands of
    /// worktrees that have no pull request attached.
    projects: Vec<(ProjectId, u64, Vec<usize>)>,
    /// Whether `shared` currently holds any pull-request work entries.
    had_work: bool,
}

impl WorkIndex {
    /// Indexes `projects` into `shared` when they changed since last time.
    pub(crate) fn observe(
        &mut self,
        projects: &SharedRevisioned<Vec<SidebarProject>>,
        shared: &Shared,
    ) {
        let revision = SharedRevisioned::revision(projects);
        if self.revision == Some(revision) {
            return;
        }
        self.revision = Some(revision);
        let mut any_pr = false;
        let same_project_order = self.projects.len() == projects.len()
            && self
                .projects
                .iter()
                .zip(projects.iter())
                .all(|((id, _, _), project)| *id == project.id);
        if same_project_order {
            for ((_, wt_rev, pr_indices), project) in self.projects.iter_mut().zip(projects.iter())
            {
                let current_rev = SharedRevisioned::revision(&project.worktrees);
                if *wt_rev != current_rev {
                    *wt_rev = current_rev;
                    pr_indices.clear();
                    for (index, worktree) in project.worktrees.iter().enumerate() {
                        if worktree
                            .pull_request()
                            .is_some_and(|row| PullRequestKey::from_url(row.url.as_str()).is_ok())
                        {
                            pr_indices.push(index);
                        }
                    }
                }
                if !pr_indices.is_empty() {
                    any_pr = true;
                }
            }
        } else {
            self.projects = projects
                .iter()
                .map(|project| {
                    let pr_indices = project
                        .worktrees
                        .iter()
                        .enumerate()
                        .filter_map(|(index, worktree)| {
                            worktree
                                .pull_request()
                                .is_some_and(|row| {
                                    PullRequestKey::from_url(row.url.as_str()).is_ok()
                                })
                                .then_some(index)
                        })
                        .collect::<Vec<_>>();
                    if !pr_indices.is_empty() {
                        any_pr = true;
                    }
                    (
                        project.id,
                        SharedRevisioned::revision(&project.worktrees),
                        pr_indices,
                    )
                })
                .collect();
        }
        if !any_pr {
            if self.had_work {
                self.had_work = false;
                shared.worked(HashMap::new());
            }
            return;
        }
        let indexed = work_indexed(projects, &self.projects);
        self.had_work = !indexed.is_empty();
        shared.worked(indexed);
    }
}

/// Each pull request a worktree of `projects` has checked out, with the
/// channels and panes working there, visiting only worktrees known to hold a
/// pull request.
fn work_indexed(
    projects: &[SidebarProject],
    pr_worktrees: &[(ProjectId, u64, Vec<usize>)],
) -> HashMap<Id, Arc<[Place]>> {
    let mut work = HashMap::<Id, Vec<Place>>::new();
    for (project, (_, _, pr_indices)) in projects.iter().zip(pr_worktrees.iter()) {
        if pr_indices.is_empty() {
            continue;
        }
        let main = project.primary.as_deref().unwrap_or(&project.repository);
        for &wt_index in pr_indices {
            let Some(worktree) = project.worktrees.get(wt_index) else {
                continue;
            };
            let Some(id) = worktree
                .pull_request()
                .and_then(|row| PullRequestKey::from_url(row.url.as_str()).ok())
                .map(|key| Id::of(&key))
            else {
                continue;
            };
            let channels = project
                .channels
                .iter()
                .filter(|channel| channel.deletion.is_none())
                .filter(|channel| {
                    channel.navigation_binding().is_some_and(|binding| {
                        binding.checkout.as_deref().unwrap_or(main) == worktree.path
                    })
                })
                .map(|channel| PlaceChannel {
                    id: channel.id,
                    title: channel.title.clone(),
                    attention: channel.attention,
                    chats: channel.chats,
                })
                .collect();
            let panes = project
                .panes
                .iter()
                .filter(|pane| pane.worktree == Some(worktree.id))
                .map(|pane| PlacePane {
                    card: pane.id,
                    title: pane.title.clone(),
                    attention: pane.attention,
                    terminal: pane.terminal,
                })
                .collect();
            work.entry(id).or_default().push(Place {
                project: project.id,
                worktree: worktree.id,
                path: worktree.path.clone(),
                name: crate::sidebar::worktree_display_name(
                    &worktree.path,
                    worktree.branch.as_deref(),
                    worktree.detached,
                ),
                channels,
                panes,
            });
        }
    }
    work.into_iter()
        .map(|(id, places)| (id, places.into()))
        .collect()
}

/// A chat's labels as they are now, for the link tips its messages were
/// laid out with. It holds them weakly: the labels hold this handle, and the
/// chat holds the labels.
#[derive(Clone, Default)]
pub struct Live(Arc<Mutex<(Weak<Labels>, u64)>>);

impl Live {
    /// The chat reads its links with `labels` from now on.
    pub fn publish(&self, labels: &Arc<Labels>) {
        *self.0.lock().unwrap_or_else(|poison| poison.into_inner()) =
            (Arc::downgrade(labels), next_generation());
    }

    /// The chat's labels, and which of them they are.
    fn current(&self) -> (Option<Arc<Labels>>, u64) {
        let current = self.0.lock().unwrap_or_else(|poison| poison.into_inner());
        (current.0.upgrade(), current.1)
    }
}

/// A number no earlier state was given, so a [`Stamp`] never mistakes a new
/// state for one freed before it.
fn next_generation() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

impl std::fmt::Debug for Live {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_tuple("Live").finish_non_exhaustive()
    }
}

/// As for [`Shared`]: a handle changes how no link reads.
impl PartialEq for Live {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Eq for Live {}

/// A pull request link in a laid-out message: which pull request it is, what
/// its label said, and where to read its card. Two tips are equal when they
/// say the same of the same pull request; where they read their cards from
/// changes how neither reads.
#[derive(Debug, PartialEq, Eq)]
pub struct LinkTip {
    key: PullRequestKey,
    address: Arc<str>,
    title: Option<String>,
    glyph: Glyph,
    kind: ReferenceKind,
    text: String,
    live: Live,
}

/// Identifies what a [`LinkTip`]'s card was read from, so a shown card can
/// tell it is out of date without reading it again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stamp {
    labels: u64,
    window: u64,
}

impl LinkTip {
    pub(crate) fn new(
        key: PullRequestKey,
        address: &str,
        label: &super::Label,
        labels: &Labels,
    ) -> Self {
        Self {
            text: label.tip(address),
            title: label.title.clone(),
            glyph: label.glyph,
            kind: label.kind,
            key,
            address: Arc::from(address),
            live: labels.live.clone(),
        }
    }

    /// What the link says in words: the reference, whole title, state and
    /// address, for assistive technology and a plain tooltip.
    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn address(&self) -> &str {
        &self.address
    }

    /// The pull request it links to.
    pub fn key(&self) -> &PullRequestKey {
        &self.key
    }

    /// What the card reads now.
    pub fn stamp(&self) -> Stamp {
        let (labels, generation) = self.live.current();
        Stamp {
            labels: generation,
            window: labels.map_or(0, |labels| labels.window.get().generation),
        }
    }

    /// The card, from the chat's labels as they are now, or from what the
    /// label said where the chat has none.
    pub fn card(&self) -> Card {
        match self.live.current().0 {
            Some(labels) => labels.card(&self.key, self.kind, &self.address),
            None => Card {
                title: self.title.clone(),
                state: self.glyph,
                ..Card::bare(&self.key, &self.address, self.kind)
            },
        }
    }
}

impl Card {
    /// A card that knows only which pull request or issue it is.
    fn bare(key: &PullRequestKey, address: &str, kind: ReferenceKind) -> Self {
        Self {
            kind,
            repository: format!("{}/{}", key.repository.owner, key.repository.name),
            number: key.number,
            address: address.to_owned(),
            title: None,
            state: None,
            author: None,
            head: None,
            base: None,
            updated_at: None,
            status: Status::default(),
            size: None,
            read_at: None,
            relation: None,
            by_agent: false,
            places: Arc::from([]),
        }
    }
}

impl Labels {
    /// The chat's labels, read through `live` by the tips laid out with them.
    #[must_use]
    pub fn live_in(mut self, live: &Live) -> Self {
        self.live = live.clone();
        self
    }

    /// What the window holds of `key`: each fact from the freshest source
    /// that has it, and status only from a source that still holds. Until a
    /// source identifies the target, the card uses the link's kind and address.
    pub fn card(&self, key: &PullRequestKey, kind: ReferenceKind, address: &str) -> Card {
        let id = Id::of(key);
        let window = self.window.get();
        let known = self.fact(&id);
        let kind = known.map_or(kind, |known| known.kind);
        let mut card = Card {
            title: known.map(|known| known.title.to_owned()),
            state: known.and_then(|known| known.glyph),
            places: window
                .work
                .get(&id)
                .cloned()
                .unwrap_or_else(|| Arc::from([])),
            ..Card::bare(key, known.map_or(address, |known| known.address), kind)
        };
        // Each source with what it read, when, and whether its state still
        // holds; the freshest first.
        let polled = window.polled(&id.repository);
        let (board_state_at, board_evidence_at) = window
            .confirmed(&id)
            .map_or((polled, polled), |(state_at, checks_at)| {
                (state_at.or(polled), checks_at.or(polled))
            });
        let mut sources = self
            .board
            .iter()
            .filter_map(|facts| facts.get(&id))
            .map(|fact| {
                let has_status = fact.details.checks.is_some()
                    || fact.details.review.is_some()
                    || fact.details.merges_cleanly.is_some();
                let read_at = if has_status {
                    board_evidence_at
                } else {
                    board_state_at
                };
                (read_at, fact.glyph.is_some(), &fact.details)
            })
            .chain(self.conversation.get(&id).map(|fact| {
                (
                    fact.details.read_at,
                    self.watched && fact.glyph.is_some(),
                    &fact.details,
                )
            }))
            .collect::<Vec<_>>();
        sources.sort_by_key(|(read_at, ..)| std::cmp::Reverse(*read_at));
        let first = |field: &dyn Fn(&Details) -> bool| {
            sources
                .iter()
                .find(|(_, _, details)| field(details))
                .map(|(_, _, details)| *details)
        };
        card.author = first(&|details| details.author.is_some()).and_then(|d| d.author.clone());
        card.head = first(&|details| details.head.is_some()).and_then(|d| d.head.clone());
        card.base = first(&|details| details.base.is_some()).and_then(|d| d.base.clone());
        card.updated_at = first(&|details| details.updated_at.is_some()).and_then(|d| d.updated_at);
        // Older daemons or cached entries may omit changed-file counts; fall
        // back to another source that read the same lines changed.
        card.size = first(&|details| details.size.is_some())
            .and_then(|d| d.size)
            .map(|size| Size {
                files: size.files.or_else(|| {
                    first(&|details| {
                        details.size.is_some_and(|other| {
                            other.files.is_some()
                                && (other.additions, other.deletions)
                                    == (size.additions, size.deletions)
                        })
                    })
                    .and_then(|d| d.size?.files)
                }),
                ..size
            });
        if let Some(fact) = self.conversation.get(&id) {
            card.relation = fact.details.relation;
            card.by_agent = fact.details.by_agent;
        }
        card.read_at = sources.iter().find_map(|(read_at, ..)| *read_at);
        let open = matches!(
            card.state,
            Some(ReferenceState::PullRequest(
                WorktreePullRequestState::Open | WorktreePullRequestState::Draft
            ))
        );
        if open {
            let current = |field: &dyn Fn(&Details) -> bool| {
                sources
                    .iter()
                    .find(|(_, holds, details)| *holds && field(details))
            };
            // A project's poll knows only the checks' verdict. Counts from an
            // older read still describe them when they reach the same verdict
            // and were read since the pull request last changed, as a push
            // that starts new checks changes it.
            let updated_at = card.updated_at;
            let checks = current(&|details| details.checks.is_some()).map(|freshest| {
                let Some(Checks::Verdict(verdict)) = &freshest.2.checks else {
                    return freshest;
                };
                current(&|details| {
                    let since_change = details
                        .read_at
                        .zip(updated_at)
                        .is_some_and(|(read, updated)| read >= updated);
                    since_change
                        && matches!(
                            &details.checks,
                            Some(counted @ Checks::Counted { .. })
                                if counted.outcome() == Some(*verdict)
                        )
                })
                .unwrap_or(freshest)
            });
            let review = current(&|details| details.review.is_some());
            let merges = current(&|details| details.merges_cleanly.is_some());
            card.status = Status {
                checks: checks.and_then(|(.., details)| details.checks.clone()),
                review: review.and_then(|(.., details)| details.review),
                merges_cleanly: merges.and_then(|(.., details)| details.merges_cleanly),
            };
            // The oldest read the status came from, so the card never says
            // it is fresher than it is.
            if let Some(oldest) = [checks, review, merges]
                .into_iter()
                .flatten()
                .map(|(read_at, ..)| *read_at)
                .min()
            {
                card.read_at = oldest;
            }
        }
        card
    }
}

#[cfg(test)]
mod tests {
    use super::super::fixture::{fixture_list, repository, row};
    use super::super::{Board, Inspected, Tooled, addressed};
    use super::*;
    use crate::sidebar::{CheckStatus, PullRequestSize, SidebarCard, SidebarChannel};
    use crate::work::{Check, CheckState, ConversationPullRequests, DiffStat, PullRequestState};

    const CONVERSATION: crate::model::TerminalId =
        crate::model::TerminalId::from_uuid(uuid::Uuid::from_u128(1));
    const ADDRESS: &str = "https://github.com/acme/widgets/pull/20";

    fn project() -> SidebarProject {
        let id = ProjectId::new();
        SidebarProject::new(
            id,
            crate::repository::RepositoryId(id.as_uuid()),
            "widgets".into(),
            "/w/widgets".into(),
            Vec::new(),
            Vec::new(),
        )
    }

    /// What a project's poll lists of #20, open, with everything it reads.
    fn polled_row(project: ProjectId) -> SidebarPullRequest {
        let mut row = SidebarPullRequest::new(
            project,
            20,
            "Retry stalled daemon handshakes".into(),
            ADDRESS.parse().unwrap(),
            "retry".into(),
            None,
            false,
            CheckStatus::Passing,
        );
        row.state = Some(WorktreePullRequestState::Open);
        row.author = Some("ada".into());
        row.base_ref = "main".into();
        row.updated_at_unix_ms = Some(500);
        row.review = Some(Review::Approved);
        row.merges_cleanly = Some(false);
        row.size = Some(PullRequestSize {
            additions: 3,
            deletions: 1,
            files: Some(2),
        });
        row
    }

    /// The inspector's list naming #20 in `state`, read at `at`, with one of
    /// its five checks failing.
    fn listed(state: PullRequestState, at: u64) -> Arc<ConversationPullRequests> {
        let mut listed = row(
            "acme",
            "widgets",
            20,
            Some(("Retry stalled daemon handshakes", state, false)),
        );
        listed.observed_at_unix_ms = Some(at);
        listed.relation = Relation::Pushed;
        listed.by_subagent = true;
        listed.diff = Some(DiffStat {
            additions: 10,
            deletions: 2,
        });
        listed.checks = vec![Check {
            name: "lint".into(),
            workflow: String::new(),
            state: CheckState::Failed,
            url: "https://github.com/acme/widgets/actions/runs/1".into(),
        }];
        let known = listed.pull_request.as_mut().unwrap();
        known.review = Some(Review::ChangesRequested);
        known.checks = Some(crate::work::Checks {
            passed: 4,
            failed: 1,
            ..Default::default()
        });
        Arc::new(ConversationPullRequests {
            issues: Vec::new(),
            pull_requests: vec![listed],
            ..fixture_list()
        })
    }

    #[test]
    fn a_card_takes_each_fact_from_the_freshest_source_that_holds_it() {
        let mut project = project();
        project.replace_pull_requests(vec![polled_row(project.id)]);
        let projects = [project];
        let acme = repository("acme", "widgets");
        let mut board = Board::default();
        board.refresh(&projects, |_| Some(&acme), |_| Some(1_000), 2_000);
        let key = addressed(ADDRESS).unwrap().0;

        // The poll alone: its verdict on the checks, with when it read them.
        let card = board
            .labels(None, &Inspected::default(), &Tooled::default(), false)
            .card(&key, ReferenceKind::PullRequest, ADDRESS);
        assert_eq!(card.repository, "acme/widgets");
        assert_eq!(
            card.title.as_deref(),
            Some("Retry stalled daemon handshakes")
        );
        assert_eq!(
            card.state,
            Some(ReferenceState::PullRequest(WorktreePullRequestState::Open))
        );
        assert_eq!(card.author.as_deref(), Some("ada"));
        assert_eq!(
            (card.head.as_deref(), card.base.as_deref()),
            (Some("retry"), Some("main"))
        );
        assert_eq!(
            card.status,
            Status {
                checks: Some(Checks::Verdict(CheckOutcome::Passing)),
                review: Some(Review::Approved),
                merges_cleanly: Some(false),
            }
        );
        assert_eq!(card.size.and_then(|size| size.files), Some(2));
        assert_eq!(card.read_at, Some(1_000));
        assert_eq!(card.relation, None);

        // The conversation's later read counts the checks and names the one
        // failing; what it does not say still comes from the poll.
        let mut inspected = Inspected::default();
        inspected.accept(CONVERSATION, &listed(PullRequestState::Open, 1_500), 1_500);
        let card = board
            .labels(None, &inspected, &Tooled::default(), true)
            .card(&key, ReferenceKind::PullRequest, ADDRESS);
        let Some(Checks::Counted { counts, failing }) = &card.status.checks else {
            panic!("counted checks, not {:?}", card.status.checks);
        };
        assert_eq!((counts.passed, counts.failed), (4, 1));
        assert_eq!(
            failing.as_ref().map(|check| check.name.as_str()),
            Some("lint")
        );
        assert_eq!(card.status.review, Some(Review::ChangesRequested));
        assert_eq!(
            card.status.merges_cleanly,
            Some(false),
            "only the poll says"
        );
        assert_eq!(card.author.as_deref(), Some("ada"), "only the poll says");
        assert_eq!(
            (card.relation, card.by_agent),
            (Some(Relation::Pushed), true)
        );
        assert_eq!(
            card.read_at,
            Some(1_000),
            "as old as the oldest status it shows"
        );

        // A pull request since merged has no checks or review to show.
        let mut inspected = Inspected::default();
        inspected.accept(
            CONVERSATION,
            &listed(PullRequestState::Merged, 1_500),
            1_500,
        );
        let card = board
            .labels(None, &inspected, &Tooled::default(), true)
            .card(&key, ReferenceKind::PullRequest, ADDRESS);
        assert_eq!(
            card.state,
            Some(ReferenceState::PullRequest(
                WorktreePullRequestState::Merged
            ))
        );
        assert!(card.status.is_empty());
        assert!(card.size.is_some(), "its size still reads");
    }

    #[test]
    fn a_fresher_verdict_keeps_the_counts_that_reach_it() {
        let acme = repository("acme", "widgets");
        let key = addressed(ADDRESS).unwrap().0;
        let mut inspected = Inspected::default();
        inspected.accept(CONVERSATION, &listed(PullRequestState::Open, 1_500), 1_500);
        let card_polled_as = |checks, updated_at| {
            let mut project = project();
            let mut row = polled_row(project.id);
            row.checks = checks;
            row.updated_at_unix_ms = Some(updated_at);
            project.replace_pull_requests(vec![row]);
            let mut board = Board::default();
            board.refresh(&[project], |_| Some(&acme), |_| Some(2_000), 2_500);
            board
                .labels(None, &inspected, &Tooled::default(), true)
                .card(&key, ReferenceKind::PullRequest, ADDRESS)
        };

        // The poll agrees the checks fail: the counts and the failing check
        // still read, as old as the conversation's read of them.
        let card = card_polled_as(CheckStatus::Failing, 500);
        let Some(Checks::Counted { counts, failing }) = &card.status.checks else {
            panic!("counted checks, not {:?}", card.status.checks);
        };
        assert_eq!((counts.passed, counts.failed), (4, 1));
        assert_eq!(
            failing.as_ref().map(|check| check.name.as_str()),
            Some("lint")
        );
        assert_eq!(card.read_at, Some(1_500));

        // The poll has since seen them pass: the counts no longer hold.
        let card = card_polled_as(CheckStatus::Passing, 500);
        assert_eq!(
            card.status.checks,
            Some(Checks::Verdict(CheckOutcome::Passing))
        );

        // Still failing, but changed since the conversation counted: a push
        // may have started other checks, so only the verdict holds.
        let card = card_polled_as(CheckStatus::Failing, 1_800);
        assert_eq!(
            card.status.checks,
            Some(Checks::Verdict(CheckOutcome::Failing))
        );
    }

    #[test]
    fn a_fresher_diff_keeps_the_file_count_of_the_same_lines() {
        let acme = repository("acme", "widgets");
        let key = addressed(ADDRESS).unwrap().0;
        // The conversation reads +10 -2 after the poll, without files.
        let mut inspected = Inspected::default();
        inspected.accept(CONVERSATION, &listed(PullRequestState::Open, 1_500), 1_500);
        let size_polled_as = |additions, deletions| {
            let mut project = project();
            let mut row = polled_row(project.id);
            row.size = Some(PullRequestSize {
                additions,
                deletions,
                files: Some(2),
            });
            project.replace_pull_requests(vec![row]);
            let mut board = Board::default();
            board.refresh(&[project], |_| Some(&acme), |_| Some(1_000), 2_000);
            board
                .labels(None, &inspected, &Tooled::default(), true)
                .card(&key, ReferenceKind::PullRequest, ADDRESS)
                .size
        };
        assert_eq!(
            size_polled_as(10, 2),
            Some(Size {
                additions: 10,
                deletions: 2,
                files: Some(2)
            })
        );
        // The poll counted other lines, so its files may be other files.
        assert_eq!(
            size_polled_as(3, 1),
            Some(Size {
                additions: 10,
                deletions: 2,
                files: None
            })
        );
    }

    #[test]
    fn a_card_leaves_out_a_status_no_current_read_confirms() {
        let mut project = project();
        project.replace_pull_requests(vec![polled_row(project.id)]);
        let projects = [project];
        let acme = repository("acme", "widgets");
        let mut board = Board::default();
        // An hour after the poll, an open pull request's state has lapsed.
        let now = 1_000 + 60 * 60 * 1_000;
        board.refresh(&projects, |_| Some(&acme), |_| Some(1_000), now);
        let card = board
            .labels(None, &Inspected::default(), &Tooled::default(), false)
            .card(
                &addressed(ADDRESS).unwrap().0,
                ReferenceKind::PullRequest,
                ADDRESS,
            );
        assert_eq!(card.state, None);
        assert!(card.status.is_empty());
        assert_eq!(card.author.as_deref(), Some("ada"), "who opened it holds");
    }

    #[test]
    fn a_card_names_where_its_branch_is_checked_out_and_who_works_there() {
        let mut project = project();
        let path = PathBuf::from("/w/widgets-retry");
        let mut worktree = crate::sidebar::SidebarWorktree::new(
            WorktreeId::new(),
            path.clone(),
            Some("retry".into()),
            false,
            false,
            None,
            None,
            None,
        );
        worktree.set_pull_request(polled_row(project.id));
        let channel = |title: &str, checkout: Option<PathBuf>| {
            let id = ChannelId::new();
            SidebarChannel::new(id, title.into(), false, None, false, 1, true, 0)
                .with_navigation_binding(crate::sidebar::navigation::ChannelBinding {
                    incarnation: crate::workspace_model::ChannelIncarnation {
                        registry: uuid::Uuid::nil(),
                        channel: id,
                        creation_ordinal: 0,
                    },
                    checkout,
                    checkout_listed: true,
                    checkout_birth: None,
                })
        };
        project.channels = vec![
            channel("Retry fix", Some(path.clone())),
            channel("Main", None),
        ];
        let pane = CardId::new();
        project.panes = vec![SidebarCard::new(
            pane,
            "Reviewer".into(),
            false,
            Some(worktree.id),
            AttentionSummary::default(),
        )];
        let worktree_id = worktree.id;
        project.worktrees = vec![worktree].into();
        let projects = SharedRevisioned::new(vec![project]);

        let mut board = Board::default();
        board.observe_work(&projects);
        let card = board
            .labels(None, &Inspected::default(), &Tooled::default(), false)
            .card(
                &addressed(ADDRESS).unwrap().0,
                ReferenceKind::PullRequest,
                ADDRESS,
            );
        let [place] = &*card.places else {
            panic!("one place, not {:?}", card.places);
        };
        assert_eq!((place.worktree, &place.path), (worktree_id, &path));
        assert_eq!(
            place
                .channels
                .iter()
                .map(|channel| channel.title.as_str())
                .collect::<Vec<_>>(),
            ["Retry fix"],
            "the main checkout's channel works elsewhere"
        );
        assert_eq!(
            place.panes.iter().map(|pane| pane.card).collect::<Vec<_>>(),
            [pane]
        );
        // Unchanged projects are not read again.
        let window = board.window.get();
        board.observe_work(&projects);
        assert!(Arc::ptr_eq(&window, &board.window.get()));
    }

    #[test]
    fn an_unread_enterprise_issue_card_keeps_the_link_destination() {
        let address = "https://ghe.example.test:8443/acme/widgets/issues/77/";
        let key = PullRequestKey::from_issue_url(address).unwrap();
        let live = Live::default();
        let labels = Arc::new(Labels::default().live_in(&live));
        live.publish(&labels);
        let tip = LinkTip::new(
            key.clone(),
            address,
            &labels.label(&key, ReferenceKind::Issue),
            &labels,
        );
        let card = tip.card();
        assert_eq!(card.kind, ReferenceKind::Issue);
        assert_eq!(card.address, address);
    }

    #[test]
    fn a_tip_reads_its_chats_current_labels_once_published() {
        let live = Live::default();
        let mut inspected = Inspected::default();
        inspected.accept(CONVERSATION, &listed(PullRequestState::Open, 1_500), 1_500);
        let board = Board::default();
        let old = Arc::new(
            board
                .labels(None, &Inspected::default(), &Tooled::default(), false)
                .live_in(&live),
        );
        live.publish(&old);
        let key = addressed(ADDRESS).unwrap().0;
        let tip = LinkTip::new(
            key.clone(),
            ADDRESS,
            &old.label(&key, ReferenceKind::PullRequest),
            &old,
        );
        assert_eq!(tip.card().state, None);
        let stamp = tip.stamp();
        let new = Arc::new(
            board
                .labels(None, &inspected, &Tooled::default(), true)
                .live_in(&live),
        );
        live.publish(&new);
        assert_ne!(tip.stamp(), stamp);
        assert_eq!(
            tip.card().state,
            Some(ReferenceState::PullRequest(WorktreePullRequestState::Open))
        );
        // Once the chat is gone, the tip says what its label said.
        drop((old, new));
        assert_eq!(tip.card().title, None);
        assert_eq!(tip.card().address, ADDRESS);
    }
}
