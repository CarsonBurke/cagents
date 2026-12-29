//! The work the inspected conversation did: the pull requests it worked on
//! and the worktrees it edited, as the daemon infers them from its transcript
//! and keeps current with GitHub, and the pull requests it only mentioned.
//!
//! Each piece of work is one row, which opens where that work is read: a
//! pull request in its own pane, a worktree's changes in an editor. Opening
//! one leaves the rest of the inspector where it was. The inspector's
//! changes and files follow the work's worktrees, so they always belong to a
//! named branch rather than to whichever card happens to be focused.
//!
//! A chat pane's inspector keeps one [`State`] for the pane's conversation.

use super::*;
use crate::design::list;
use crate::pull_request_observations::Observations;
use crate::ui_controls::ReferenceState;
use crate::work::{
    Check, ConversationIssue, ConversationPullRequest, ConversationPullRequests,
    ConversationWorktree, TranscriptCoverage,
};
use cagents_ui_transcript::chat_ui::pull_request_links::{
    conversation_evidence_at, conversation_read_at,
};
use cagents_work_client as work_client;
use cosmic::iced::futures::SinkExt;

/// A pull request lists this many of its checks beneath its row, the ones
/// most in need of attention first, before pointing at the rest on GitHub.
const CHECKS_SHOWN: usize = 6;
/// A run's page lists this many of the issues its chat named, the latest
/// first, and counts the rest.
const RUN_ISSUES_SHOWN: usize = 6;
/// While GitHub cannot be reached, a row checked longer ago than this says
/// when it was.
const STALE_AFTER_MS: u64 = 5 * 60 * 1000;
/// How long the Work rows keep their order once sorted by when each last
/// changed. An agent editing two worktrees by turns would otherwise swap
/// them on every edit; at most once a minute, a row the user is about to
/// press stays where it is.
const RESORT_AFTER_MS: u64 = 60 * 1000;

/// One row of the Work section.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Work<'a> {
    /// A pull request the conversation worked on, with the worktree where it
    /// edited its branch when there is one.
    PullRequest {
        row: &'a ConversationPullRequest,
        worktree: Option<&'a ConversationWorktree>,
    },
    /// A worktree the conversation edited whose branch has no pull request
    /// it worked on.
    Worktree(&'a ConversationWorktree),
}

impl<'a> Work<'a> {
    /// Whether it is the pull request `key` names.
    pub(crate) fn is(&self, key: &PullRequestKey) -> bool {
        self.pull_request().is_some_and(|row| names(key, row))
    }

    /// The worktree it was done in, when it has one here.
    pub(crate) fn checkout(self) -> Option<&'a ConversationWorktree> {
        match self {
            Self::PullRequest { worktree, .. } => worktree,
            Self::Worktree(worktree) => Some(worktree),
        }
    }

    /// The folder of that worktree.
    pub(crate) fn worktree(self) -> Option<&'a Path> {
        self.checkout().map(|worktree| worktree.path.as_path())
    }

    /// The branch checked out in that worktree.
    pub(crate) fn branch(self) -> Option<&'a str> {
        self.checkout()?.branch.as_deref()
    }

    /// The pull request it is, when it is one.
    pub(crate) fn pull_request(self) -> Option<&'a ConversationPullRequest> {
        match self {
            Self::PullRequest { row, .. } => Some(row),
            Self::Worktree(_) => None,
        }
    }
}

/// The pull request `row` lists.
fn key_of(row: &ConversationPullRequest) -> PullRequestKey {
    PullRequestKey {
        repository: row.repository.clone(),
        number: row.number,
    }
}

/// Whether `row` lists the pull request `key` names.
fn names(key: &PullRequestKey, row: &ConversationPullRequest) -> bool {
    row.number == key.number && row.repository.same_repository(&key.repository)
}

/// What a worktree goes by: the branch checked out there, or its folder
/// while it is on none.
pub(super) fn worktree_branch(worktree: &ConversationWorktree) -> String {
    worktree.branch.clone().unwrap_or_else(|| {
        worktree
            .path
            .file_name()
            .map_or_else(String::new, |name| name.to_string_lossy().into_owned())
    })
}

#[derive(Debug, Clone)]
pub enum Watch {
    Listed {
        conversation: TerminalId,
        revision: u64,
        list: Arc<ConversationPullRequests>,
        /// The first list on a connection: its revision starts afresh.
        first: bool,
    },
    Lost {
        conversation: TerminalId,
        error: String,
    },
}

#[cfg(test)]
thread_local! {
    /// How many times this thread built a conversation's work, for tests
    /// that a view showing only its count never builds it.
    pub(in crate::app) static WORK_BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[derive(Debug, Default)]
pub struct State {
    pub(super) conversation: Option<TerminalId>,
    revision: u64,
    /// What the daemon listed, with what the window knows of the pull requests
    /// it couldn't describe.
    listed: Option<Arc<ConversationPullRequests>>,
    /// `listed` as shown: each pull request as the window last saw it.
    list: Option<Arc<ConversationPullRequests>>,
    /// The Work rows in the order they are shown: the work that changed
    /// most recently first, as of [`Self::sorted_at_unix_ms`]. Between
    /// sorts no row moves, so a list that fills in while GitHub answers
    /// never moves a row the user may be about to click: work found later
    /// goes after what is shown, and a worktree found to head a pull
    /// request becomes that pull request's row where it is.
    slots: Vec<Slot>,
    /// Where `list` has the work of each row, in the order they are shown,
    /// and then any it names that has no row yet. Found once per list and
    /// placement rather than on every frame: a chat whose agents worked on
    /// hundreds of pull requests lists them all.
    order: Vec<Listed>,
    /// The worktree the changes and files follow until another is asked
    /// for, where the conversation doesn't edit the one it runs in. Kept
    /// across sorts, so they don't change under the reader.
    followed: Option<PathBuf>,
    /// When the rows were last sorted, by the daemon's clock, which each
    /// list is dated by; `None` before any were shown.
    sorted_at_unix_ms: Option<u64>,
    /// The moment its pull requests' states were last held to, by the rule
    /// the chat's links follow (see [`State::hold_pull_requests`]).
    held_at: u64,
    /// Cached next lapse timestamp for `self.list` at `self.held_at`:
    /// `None` before computed or after `self.list` changes; `Some(None)` when
    /// no listed pull request can still lapse.
    lapses_at: Option<Option<u64>>,
    /// The list, and when it next lapses, that [`State::changed_run_work`]
    /// last answered for.
    run_work_of: Option<RunWorkOf>,
}

type RunWorkOf = (Option<Arc<ConversationPullRequests>>, Option<Option<u64>>);

/// Where a list has one piece of work: at which of its pull requests, and of
/// its worktrees.
#[derive(Debug, Clone, Copy)]
enum Listed {
    PullRequest { row: usize, worktree: Option<usize> },
    Worktree(usize),
}

impl Listed {
    /// The work `list` names, as the daemon orders it: pull requests first,
    /// each with the worktree whose branch it is from, then the worktrees
    /// none of them is from. One still [`awaited`] is left out unless it
    /// `shows` already.
    fn all(
        list: &ConversationPullRequests,
        shows: impl Fn(&ConversationPullRequest) -> bool,
    ) -> Vec<Self> {
        // A worktree's pull request is of the conversation's own repository.
        let own = |row: &ConversationPullRequest| {
            list.repository
                .as_ref()
                .is_some_and(|own| own.same_repository(&row.repository))
        };
        let mut heading = HashMap::new();
        for (index, worktree) in list.worktrees.iter().enumerate() {
            if let Some(number) = worktree.pull_request {
                heading.entry(number).or_insert(index);
            }
        }
        let mut alone = vec![true; list.worktrees.len()];
        let mut all = Vec::with_capacity(list.pull_requests.len() + alone.len());
        for (index, row) in list.pull_requests.iter().enumerate() {
            if !row.relation.worked_on() || (awaited(list, row) && !shows(row)) {
                continue;
            }
            let worktree = heading.get(&row.number).copied().filter(|_| own(row));
            if let Some(worktree) = worktree {
                alone[worktree] = false;
            }
            all.push(Self::PullRequest {
                row: index,
                worktree,
            });
        }
        let alone = alone.into_iter().enumerate().filter(|(_, alone)| *alone);
        all.extend(alone.map(|(index, _)| Self::Worktree(index)));
        all
    }

    /// The work it is in `list`, the one it was found in.
    fn work(self, list: &ConversationPullRequests) -> Work<'_> {
        match self {
            Self::PullRequest { row, worktree } => Work::PullRequest {
                row: &list.pull_requests[row],
                worktree: worktree.map(|worktree| &list.worktrees[worktree]),
            },
            Self::Worktree(worktree) => Work::Worktree(&list.worktrees[worktree]),
        }
    }
}

/// What one Work row is known by: its pull request, its worktree, or both
/// once the worktree is found to head the pull request.
#[derive(Debug, Clone)]
struct Slot {
    pull_request: Option<(GitHubRepoKey, u64)>,
    worktree: Option<PathBuf>,
}

impl Slot {
    fn of(work: &Work<'_>) -> Self {
        Self {
            pull_request: work
                .pull_request()
                .map(|row| (row.repository.clone(), row.number)),
            worktree: work.worktree().map(Path::to_path_buf),
        }
    }

    fn pull_request(&self) -> Option<(&GitHubRepoKey, u64)> {
        self.pull_request
            .as_ref()
            .map(|(repository, number)| (repository, *number))
    }

    /// Whether `work` is this row's pull request or is in its worktree.
    fn names(&self, work: &Work<'_>) -> bool {
        self.same_pull_request(work.pull_request().map(|row| (&row.repository, row.number)))
            || self.same_worktree(work.worktree())
    }

    fn same_pull_request(&self, other: Option<(&GitHubRepoKey, u64)>) -> bool {
        matches!(
            (self.pull_request(), other),
            (Some((known, known_number)), Some((repository, number)))
                if known_number == number && known.same_repository(repository)
        )
    }

    fn same_worktree(&self, other: Option<&Path>) -> bool {
        other.is_some() && self.worktree.as_deref() == other
    }
}

/// What the user chose in each conversation's inspector, so returning to
/// one shows what they left it showing, in whichever pane shows it. Every
/// pane's inspector shares these, so a pane that closes, or a conversation
/// reopened in another pane, loses nothing chosen in it.
#[derive(Debug, Default)]
pub struct Choices(HashMap<TerminalId, Chosen>);

impl Choices {
    /// Has every open Merged row start again at its first [`PAGE`].
    pub(super) fn start_merged_over(&mut self) {
        for chosen in self.0.values_mut() {
            chosen.more_merged = 0;
        }
    }
}

/// Whether `list` comes from a transcript not yet read, and so says nothing
/// about the conversation's work.
fn unread(list: &ConversationPullRequests) -> bool {
    list.transcript == TranscriptCoverage::Pending
        && list.pull_requests.is_empty()
        && list.worktrees.is_empty()
}

/// Whether `row` waits for GitHub to describe it. A conversation's agents can
/// have worked on hundreds of pull requests, whose numbers alone tell a person
/// nothing; while GitHub can't be read, that is all there is to show.
fn awaited(list: &ConversationPullRequests, row: &ConversationPullRequest) -> bool {
    row.by_subagent
        && row.relation.worked_on()
        && row.pull_request.is_none()
        && list.forge_error.is_none()
}

/// What the user chose in one conversation's inspector.
#[derive(Debug, Default)]
struct Chosen {
    /// The worktree whose changes and files they asked for.
    worktree: Option<PathBuf>,
    /// The pull request whose checks are listed beneath its row.
    checks: Option<PullRequestKey>,
    /// How many merged pull requests past the first [`PAGE`] the open Merged
    /// row lists.
    more_merged: usize,
}

impl State {
    pub(super) fn update(&mut self, watch: Watch, seen: &Observations) {
        match watch {
            Watch::Listed {
                conversation,
                revision,
                mut list,
                first,
            } => {
                if self.conversation != Some(conversation) || (!first && revision <= self.revision)
                {
                    return;
                }
                self.revision = revision;
                // A daemon that has only begun reading the conversation
                // again, as after it restarts, names nothing yet, or only
                // what its agents did. The list already held stays until that
                // read says otherwise, so its Work section doesn't vanish for
                // a read and come back.
                if let Some(held) = &self.list
                    && list.transcript == TranscriptCoverage::Pending
                    && (held.transcript != TranscriptCoverage::Pending || unread(&list))
                {
                    return;
                }
                // What was shown of a pull request stays until the daemon can
                // describe it again.
                if let Some(shown) = &self.list {
                    memory::fill_shared(&mut list, shown);
                }
                self.listed = Some(list);
                self.show_pull_requests(seen);
            }
            // The last list stays: it is what was true, and the daemon's own
            // health is reported elsewhere.
            Watch::Lost {
                conversation,
                error,
            } => {
                tracing::debug!(%conversation, %error, "chat pull requests unavailable")
            }
        }
    }

    /// Shows what `remembered` says of the pull requests the daemon couldn't
    /// describe.
    pub(super) fn recall(&mut self, remembered: &ConversationPullRequests, seen: &Observations) {
        if (self.listed.as_mut()).is_some_and(|list| memory::fill_shared(list, remembered)) {
            self.show_pull_requests(seen);
        }
    }

    /// Shows the list's pull requests as the newest read the window has seen,
    /// and returns the conversation when that changed the list.
    pub(super) fn show_pull_requests(&mut self, seen: &Observations) -> Option<TerminalId> {
        let shown = seen.show_conversation(self.listed.as_ref()?);
        let changed = self.list.as_ref() != Some(&shown);
        self.order = Listed::all(&shown, |row| self.shows(row));
        self.order.sort_by_cached_key(|listed| {
            let work = listed.work(&shown);
            self.slots
                .iter()
                .position(|slot| slot.names(&work))
                .unwrap_or(usize::MAX)
        });
        self.list = Some(shown);
        self.lapses_at = None;
        changed.then_some(self.conversation).flatten()
    }

    /// Whether the pull request `row` names is listed already. One listed by
    /// its number alone, from while GitHub couldn't be read, stays until it is
    /// described, rather than leave and come back.
    fn shows(&self, row: &ConversationPullRequest) -> bool {
        let rows = self.rows();
        self.order.iter().any(|listed| match listed {
            Listed::PullRequest { row: shown, .. } => {
                let shown = &rows[*shown];
                shown.number == row.number && shown.repository.same_repository(&row.repository)
            }
            Listed::Worktree(_) => false,
        })
    }

    /// Holds the listed pull requests' states to what their last reads still
    /// vouch for at `now`, as the chat's links to them do, and returns when
    /// time alone next changes that.
    pub(super) fn hold_pull_requests(&mut self, now: u64) -> Option<u64> {
        let moved_backward = now < self.held_at;
        self.held_at = now;
        if !moved_backward
            && let Some(lapses_at) = self.lapses_at
            && lapses_at.is_none_or(|at| at > now)
        {
            return lapses_at;
        }
        let lapses_at = self.list.as_deref().and_then(|list| {
            list.pull_requests
                .iter()
                .flat_map(|row| {
                    let Some(pr) = row.pull_request.as_ref() else {
                        return [None, None];
                    };
                    let state = crate::sidebar::WorktreePullRequestState::from_work(pr);
                    let state_until = Some(state.holds_until(conversation_read_at(row)));
                    let evidence_until = (pr.state == crate::work::PullRequestState::Open
                        && (!row.checks.is_empty() || pr.review.is_some()))
                    .then(|| state.holds_until(conversation_evidence_at(row)));
                    [state_until, evidence_until]
                })
                .flatten()
                .chain(list.issues.iter().map(|issue| {
                    ReferenceState::Issue(issue.state).holds_until(issue.observed_at_unix_ms)
                }))
                .filter(|&until| until > now && until != u64::MAX)
                .min()
        });
        self.lapses_at = Some(lapses_at);
        lapses_at
    }

    /// The inspected conversation's latest list, with its revision.
    pub(super) fn latest_list(&self) -> Option<(TerminalId, u64, &Arc<ConversationPullRequests>)> {
        Some((self.conversation?, self.revision, self.list.as_ref()?))
    }

    /// Follows the pane's conversation, and reports whether it changed.
    pub(super) fn retarget(&mut self, conversation: Option<TerminalId>) -> bool {
        if self.conversation == conversation {
            return false;
        }
        *self = Self {
            conversation,
            ..Self::default()
        };
        true
    }

    /// The pull requests the conversation only mentioned, as rows of the
    /// Mentioned section, when the settings list them. None is checked out
    /// for this conversation, so none has a worktree.
    pub(crate) fn mentioned(&self, show_mentions: bool) -> Vec<Work<'_>> {
        if !show_mentions {
            return Vec::new();
        }
        self.rows()
            .iter()
            .filter(|row| !row.relation.worked_on())
            .map(|row| Work::PullRequest {
                row,
                worktree: None,
            })
            .collect()
    }

    /// Every piece of work the conversation did, in the order
    /// [`Self::place`] last placed its rows; work it hasn't placed goes
    /// last.
    pub(crate) fn work(&self) -> Vec<Work<'_>> {
        #[cfg(test)]
        WORK_BUILDS.with(|builds| builds.set(builds.get() + 1));
        self.list.as_deref().map_or_else(Vec::new, |list| {
            self.order.iter().map(|listed| listed.work(list)).collect()
        })
    }

    /// The worktree of `work` the inspector's changes and files show: the
    /// one asked for, else the one the conversation runs in, `here`, else
    /// the one they follow. Only a worktree `openable` says Projects lists
    /// can be shown, so `None` when the work is in none of those.
    pub(crate) fn changes<'w>(
        &self,
        choices: &Choices,
        work: &[Work<'w>],
        here: Option<&Path>,
        openable: &dyn Fn(&Path) -> bool,
    ) -> Option<&'w ConversationWorktree> {
        let at = |path: &Path| {
            work.iter()
                .filter_map(|work| work.checkout())
                .find(|worktree| worktree.path == path && openable(path))
        };
        self.chosen(choices)
            .and_then(|chosen| at(chosen.worktree.as_deref()?))
            .or_else(|| here.and_then(at))
            .or_else(|| self.followed_in(work, openable))
    }

    /// The worktree of `work` the changes and files follow: the one they do
    /// already, while it is still among those `openable` lists, else the
    /// first that is.
    fn followed_in<'w>(
        &self,
        work: &[Work<'w>],
        openable: &dyn Fn(&Path) -> bool,
    ) -> Option<&'w ConversationWorktree> {
        let mut first = None;
        for worktree in work.iter().filter_map(|work| work.checkout()) {
            if !openable(&worktree.path) {
                continue;
            }
            if self.followed.as_ref() == Some(&worktree.path) {
                return Some(worktree);
            }
            first.get_or_insert(worktree);
        }
        first
    }

    /// Fits the latest list into the rows shown, and keeps the worktree the
    /// changes and files follow while `openable` says Projects lists it.
    ///
    /// The first rows shown, and every row once [`RESORT_AFTER_MS`] has
    /// passed since the last sort, are sorted by when their work last
    /// changed, most recent first (see [`changed_at`]). Otherwise a row
    /// keeps its place while anything it is known by is still listed,
    /// taking on what the list now knows it by; two rows the list finds are
    /// one piece of work become one, in the earlier's place; and work the
    /// list names for the first time goes last. A row whose work is no
    /// longer listed leaves. Placing the same list again changes nothing
    /// until the next sort is due.
    pub(super) fn place(&mut self, openable: &dyn Fn(&Path) -> bool) {
        let Some(list) = self.list.clone() else {
            return;
        };
        let now = list.generated_at_unix_ms;
        let mut order = Listed::all(&list, |row| self.shows(row));
        let work: Vec<Work<'_>> = order.iter().map(|listed| listed.work(&list)).collect();
        self.followed = self
            .followed_in(&work, openable)
            .map(|worktree| worktree.path.clone());
        let due = self
            .sorted_at_unix_ms
            .is_none_or(|at| now.saturating_sub(at) >= RESORT_AFTER_MS);
        if self.slots.is_empty() || due {
            // Stable, so work with the same time, or none, keeps the
            // daemon's order.
            order.sort_by_cached_key(|listed| std::cmp::Reverse(changed_at(&listed.work(&list))));
            self.slots = (order.iter())
                .map(|listed| Slot::of(&listed.work(&list)))
                .collect();
            self.sorted_at_unix_ms = (!order.is_empty()).then_some(now);
            self.order = order;
            return;
        }
        let listed: Vec<Slot> = work.iter().map(Slot::of).collect();
        // Each row goes to the work with its pull request, else to the work
        // in its worktree, so a worktree moved to another pull request's
        // branch takes no row from a pull request still listed.
        let owners: Vec<Option<usize>> = self
            .slots
            .iter()
            .map(|known| {
                listed
                    .iter()
                    .position(|slot| known.same_pull_request(slot.pull_request()))
                    .or_else(|| {
                        listed
                            .iter()
                            .position(|slot| known.same_worktree(slot.worktree.as_deref()))
                    })
            })
            .collect();
        let mut places = vec![usize::MAX; listed.len()];
        for (place, owner) in owners.into_iter().enumerate().rev() {
            if let Some(index) = owner {
                places[index] = place;
            }
        }
        // Stable, so new work keeps the daemon's order among itself.
        let mut placed: Vec<_> = places.into_iter().zip(order).zip(listed).collect();
        placed.sort_by_key(|((place, _), _)| *place);
        (self.order, self.slots) = placed
            .into_iter()
            .map(|((_, listed), slot)| (listed, slot))
            .unzip();
    }

    fn chosen<'c>(&self, choices: &'c Choices) -> Option<&'c Chosen> {
        choices.0.get(&self.conversation?)
    }

    /// Shows the changes and files of the conversation's worktree at `path`.
    pub(super) fn choose_changes(&self, choices: &mut Choices, path: PathBuf) {
        if let Some(conversation) = self.conversation {
            choices.0.entry(conversation).or_default().worktree = Some(path);
        }
    }

    /// Lists pull request `key`'s checks beneath its row, or folds them
    /// while they are. One pull request's are listed at a time.
    pub(super) fn toggle_checks(&self, choices: &mut Choices, key: PullRequestKey) {
        let Some(conversation) = self.conversation else {
            return;
        };
        let Some(row) = self.rows().iter().find(|row| names(&key, row)) else {
            return;
        };
        let listed = self.checks_listed(choices, row);
        choices.0.entry(conversation).or_default().checks = (!listed).then_some(key);
    }

    /// Has the open Merged row list a [`PAGE`] more.
    pub(super) fn list_more_merged(&self, choices: &mut Choices) {
        if let Some(conversation) = self.conversation {
            choices.0.entry(conversation).or_default().more_merged += PAGE;
        }
    }

    /// How many past the first [`PAGE`] the open Merged row lists.
    pub(super) fn more_merged(&self, choices: &Choices) -> usize {
        self.chosen(choices).map_or(0, |chosen| chosen.more_merged)
    }

    /// Whether `row`'s checks are listed beneath it.
    fn checks_listed(&self, choices: &Choices, row: &ConversationPullRequest) -> bool {
        lists_checks(row, self.held_at)
            && self
                .chosen(choices)
                .and_then(|chosen| chosen.checks.as_ref())
                .is_some_and(|key| names(key, row))
    }

    pub(super) fn rows(&self) -> &[ConversationPullRequest] {
        self.list
            .as_deref()
            .map_or(&[], |list| list.pull_requests.as_slice())
    }

    /// The worktrees the conversation edited, most recently edited first.
    pub(super) fn worktrees(&self) -> &[ConversationWorktree] {
        self.list
            .as_deref()
            .map_or(&[], |list| list.worktrees.as_slice())
    }

    /// What the edited worktree at `path` goes by.
    pub(super) fn worktree_label(&self, path: &Path) -> Option<String> {
        self.worktrees()
            .iter()
            .find(|worktree| worktree.path == path)
            .map(worktree_branch)
    }

    /// What the conversation worked on, as the page of the automation run
    /// it was says it, or `None` while that is not read, or while what its
    /// transcript names is not settled as pull requests or as nothing.
    ///
    /// Issues it named are shown even then: they may be all a run that looks
    /// for bugs leaves behind. Its rows keep the daemon's order, strongest
    /// relation first, for the reader wants what the run made before what it
    /// touched.
    pub(super) fn run_work(&self) -> Option<crate::automation_ui::RunWork> {
        let list = self.list.as_deref().filter(|list| !unread(list))?;
        let listed = Listed::all(list, |row| self.shows(row));
        let awaits = list.pull_requests.iter().any(|row| awaited(list, row));
        let unnamed = list.pull_requests.is_empty()
            && matches!(
                list.transcript,
                TranscriptCoverage::Complete | TranscriptCoverage::Partial
            );
        let unsettled = listed.is_empty() && (awaits || unnamed);
        if unsettled && list.issues.is_empty() {
            return None;
        }
        let items = listed
            .into_iter()
            .filter_map(|listed| run_work_item(list, self.held_at, &listed.work(list)))
            .collect();
        Some(crate::automation_ui::RunWork {
            items,
            issues: list
                .issues
                .iter()
                .take(RUN_ISSUES_SHOWN)
                .map(|issue| run_issue(list, self.held_at, issue))
                .collect(),
            more_issues: list.issues.len().saturating_sub(RUN_ISSUES_SHOWN),
            note: coverage_note(&list.transcript),
            unknown: unsettled || matches!(list.transcript, TranscriptCoverage::Unavailable { .. }),
        })
    }

    /// [`State::run_work`], when the list or what its reads vouch for changed
    /// since this last returned it.
    pub(super) fn changed_run_work(&mut self) -> Option<Option<crate::automation_ui::RunWork>> {
        let same = self.run_work_of.as_ref().is_some_and(|(list, lapses_at)| {
            *lapses_at == self.lapses_at
                && match (list, &self.list) {
                    (Some(shown), Some(list)) => Arc::ptr_eq(shown, list),
                    (None, None) => true,
                    _ => false,
                }
        });
        if same {
            return None;
        }
        self.run_work_of = Some((self.list.clone(), self.lapses_at));
        Some(self.run_work())
    }

    /// How many rows the Work section lists: every pull request the
    /// conversation worked on and every edited worktree none of them shows.
    pub(crate) fn work_count(&self) -> usize {
        self.order.len()
    }

    /// Whether the Work section lists anything.
    pub(super) fn lists_work(&self) -> bool {
        !self.order.is_empty()
    }

    /// Whether the Work section lists a pull request.
    pub(super) fn lists_pull_requests(&self) -> bool {
        (self.order.iter()).any(|listed| matches!(listed, Listed::PullRequest { .. }))
    }
}

/// `issue` as a run's page says it, without a state no recent read confirms.
fn run_issue(
    list: &ConversationPullRequests,
    now: u64,
    issue: &ConversationIssue,
) -> crate::automation_ui::NamedIssue {
    let own = list
        .repository
        .as_ref()
        .is_some_and(|own| own.same_repository(&issue.repository));
    let number = if own {
        format!("#{}", issue.number)
    } else {
        format!("{}#{}", repository_label(&issue.repository), issue.number)
    };
    let state = ReferenceState::Issue(issue.state);
    let state = (state.holds_until(issue.observed_at_unix_ms) > now).then_some(state);
    crate::automation_ui::NamedIssue {
        title: issue.title.clone(),
        facts: match state {
            Some(state) => format!("{number} · {}", state.label()),
            None => number,
        },
        state,
        url: issue.url.clone(),
    }
}

/// `work` as a run's page says it. A branch that was only checked out is
/// nothing the run did, unlike the files it edited there.
fn run_work_item(
    list: &ConversationPullRequests,
    now: u64,
    work: &Work<'_>,
) -> Option<crate::automation_ui::WorkItem> {
    use crate::{automation_ui::WorkItem, sidebar::WorktreePullRequestState, work::Relation};
    match *work {
        Work::PullRequest { row, worktree } => {
            let did = match row.relation {
                Relation::Created => "Opened",
                Relation::Pushed => "Pushed to",
                Relation::Edited => "Edited files for",
                Relation::Updated => "Updated",
                Relation::Reviewed => "Reviewed or commented on",
                Relation::CheckedOut | Relation::Mentioned => {
                    return run_work_item(list, now, &Work::Worktree(worktree?));
                }
            };
            let number = number_label(Some(list), row);
            let last_state = row
                .pull_request
                .as_ref()
                .map(WorktreePullRequestState::from_work);
            let holds = crate::ui_controls::Holds::at(now, conversation_read_at(row));
            let state = holds.shown(last_state);
            let mut facts = vec![
                format!("{did} {number}"),
                match state {
                    Some(state) => state.label().to_owned(),
                    None if last_state.is_some() => holds.lapsed_words(last_state),
                    None => "State not known yet".to_owned(),
                },
            ];
            // Checks that no recent read confirms are not passed off as
            // current, and none listed is not said to have passed.
            facts.extend(
                crate::ui_controls::ChecksSummary::of(row.checks.iter().map(|check| check.state))
                    .filter(|_| lists_checks(row, now))
                    .map(|checks| checks.name()),
            );
            facts.extend(
                head_marks(row, worktree)
                    .into_iter()
                    .map(|mark| mark.label().to_owned()),
            );
            facts.extend(
                worktree
                    .and_then(uncommitted)
                    .map(|left| format!("{left} there now")),
            );
            Some(WorkItem::PullRequest {
                title: row
                    .pull_request
                    .as_ref()
                    .map_or(number, |pull_request| pull_request.title.clone()),
                state,
                facts: facts.join(" · "),
                url: row.url(),
            })
        }
        Work::Worktree(worktree) => {
            // What is there now may be another's since.
            let left = uncommitted(worktree).map_or_else(
                || {
                    match worktree.changed_paths {
                        Some(_) => "Nothing uncommitted there now",
                        None => "Changes not known yet",
                    }
                    .to_owned()
                },
                |left| format!("{left} there now"),
            );
            Some(WorkItem::Worktree {
                branch: worktree_branch(worktree),
                facts: format!(
                    "Edited files here · {left} · {}",
                    crate::ui_controls::display_path(&worktree.path)
                ),
            })
        }
    }
}

/// When `work` last changed, for ordering the Work rows: its worktree's files
/// or commits, else, for a pull request with no worktree here, when GitHub
/// last updated it, as the Work board dates its cards. Work with neither
/// sorts last.
fn changed_at(work: &Work<'_>) -> Option<u64> {
    match work {
        Work::PullRequest { row, worktree } => worktree
            .and_then(|worktree| worktree.last_activity_unix_ms)
            .or_else(|| {
                let updated = row
                    .pull_request
                    .as_ref()?
                    .updated_at
                    .parse::<jiff::Timestamp>();
                u64::try_from(updated.ok()?.as_millisecond()).ok()
            }),
        Work::Worktree(worktree) => worktree.last_activity_unix_ms,
    }
}

/// The daemon's lists for one conversation, from a thread that holds the
/// subscription. Dropping the stream hangs the connection up, so the daemon
/// stops reading the conversation for this window.
pub(super) fn subscription(conversation: TerminalId) -> Subscription<Watch> {
    Subscription::run_with(conversation, |conversation| stream(*conversation))
}

fn stream(conversation: TerminalId) -> impl cosmic::iced::futures::Stream<Item = Watch> {
    cosmic::iced::stream::channel(4, async move |mut output| {
        let (sender, receiver) = async_channel::bounded(1);
        let hangup = Arc::new(Mutex::new(None));
        let held = hangup.clone();
        let spawned = std::thread::Builder::new()
            .name("cagents-conversation-pull-requests".into())
            .spawn(move || {
                while !sender.is_closed() {
                    let watched = watch(conversation, &sender, &held);
                    if let Some(hangup) = held.lock().unwrap_or_else(|p| p.into_inner()).take() {
                        hangup.hang_up();
                    }
                    let refused = watched.as_ref().err().and_then(refusal_delay);
                    if let Err(error) = watched
                        && sender
                            .send_blocking(Watch::Lost {
                                conversation,
                                error: error.to_string(),
                            })
                            .is_err()
                    {
                        break;
                    }
                    match refused {
                        Some(delay) => std::thread::sleep(delay),
                        None => crate::daemon_health::wait_to_retry(|| sender.is_closed()),
                    }
                }
            });
        if let Err(error) = spawned {
            let _ = output
                .send(Watch::Lost {
                    conversation,
                    error: error.to_string(),
                })
                .await;
            return;
        }
        let _hangup = HangUpOnDrop(hangup);
        while let Ok(watch) = receiver.recv().await {
            if output.send(watch).await.is_err() {
                break;
            }
        }
    })
}

/// How long a reader of the daemon waits before connecting again after an
/// `error` that is a refusal the daemon will repeat, rather than asking again
/// every few seconds. After any other it waits for the daemon itself; see
/// [`crate::daemon_health::wait_to_retry`].
pub(in crate::app) fn refusal_delay(error: &crate::control::ControlError) -> Option<Duration> {
    matches!(
        error,
        crate::control::ControlError::Remote {
            retryable: false,
            ..
        }
    )
    .then_some(Duration::from_secs(30))
}

fn watch(
    conversation: TerminalId,
    sender: &async_channel::Sender<Watch>,
    hangup: &Mutex<Option<crate::control::Hangup>>,
) -> Result<(), crate::control::ControlError> {
    // Never start a daemon merely to watch it.
    let socket = crate::terminal::ipc::daemon_socket_path()
        .map_err(crate::control::ControlError::Connect)?;
    let mut client = crate::control::ControlClient::connect(&socket)?;
    *hangup.lock().unwrap_or_else(|p| p.into_inner()) = Some(client.hangup()?);
    if sender.is_closed() {
        return Ok(());
    }
    let (mut revision, list) =
        work_client::watch_conversation_pull_requests(&mut client, conversation)?;
    let mut first = true;
    let mut list = list;
    loop {
        if sender
            .send_blocking(Watch::Listed {
                conversation,
                revision,
                list: Arc::new(list),
                first,
            })
            .is_err()
        {
            return Ok(());
        }
        first = false;
        (revision, list) = work_client::next_conversation_pull_requests(&mut client, revision)?;
    }
}

struct HangUpOnDrop(Arc<Mutex<Option<crate::control::Hangup>>>);

impl Drop for HangUpOnDrop {
    fn drop(&mut self) {
        if let Some(hangup) = self.0.lock().unwrap_or_else(|p| p.into_inner()).as_ref() {
            hangup.hang_up();
        }
    }
}

/// Between the list's rows.
pub(super) const ROW_SPACING: f32 = space::XXS;
/// Above and below the list's notes.
const NOTE_PADDING: f32 = space::XS;

/// Native focus and press state follow the identified action if rows move.
fn row_key(work: Work<'_>, part: &[u8]) -> [u8; 32] {
    let mut hash = blake3::Hasher::new();
    hash.update(part);
    if let Some(row) = work.pull_request() {
        hash.update(b"pr\0")
            .update(&row.number.to_le_bytes())
            .update(row.repository.gh_selector().to_ascii_lowercase().as_bytes());
    } else if let Some(path) = work.worktree() {
        hash.update(b"checkout\0")
            .update(path.as_os_str().as_encoded_bytes());
    }
    *hash.finalize().as_bytes()
}

/// The merged pull requests a Work list folds into one row, so they don't
/// crowd out the work still going: only once at least this many have
/// merged...
const FOLD_MERGED_AT: usize = 5;
/// ...in a list of at least this many rows. A short list stays flat.
const FOLD_LIST_AT: usize = 8;

/// How many merged pull requests an open fold or a search lists at first,
/// and how many more each press of the "Show more" row adds.
pub(super) const PAGE: usize = 50;

/// One row of a Work or Mentioned list: a piece of work, the row the merged
/// pull requests fold into, or the row that lists more.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Entry<'w> {
    Work(Work<'w>),
    /// `count` merged pull requests, listed after it while `open`.
    Merged {
        count: usize,
        open: bool,
    },
    /// `hidden` more merged pull requests than are listed, `next` first.
    More {
        next: Work<'w>,
        hidden: usize,
    },
}

/// Whether `work` is a pull request that merged, as last read.
pub(super) fn merged(work: &Work<'_>) -> bool {
    work.pull_request()
        .and_then(|row| row.pull_request.as_ref())
        .is_some_and(|pull_request| pull_request.state == crate::work::PullRequestState::Merged)
}

/// Whether `work` matches the search `query`, already lowercased: its
/// title, number, branch or folder name holds it. A query of digits, with
/// or without `#`, finds the pull request by number, and `#` alone, as on
/// the way to one, every pull request.
pub(crate) fn matches(work: &Work<'_>, query: &str) -> bool {
    let holds = |text: &str| text.to_lowercase().contains(query);
    if let Some(row) = work.pull_request() {
        // Digits find a number by its start; with a # they find only that.
        let (number, only) = match query.strip_prefix('#') {
            Some(number) => (number, true),
            None => (query, false),
        };
        if (only || !number.is_empty()) && number.chars().all(|c| c.is_ascii_digit()) {
            if row.number.to_string().starts_with(number) {
                return true;
            }
            if only {
                return false;
            }
        }
        if row
            .pull_request
            .as_ref()
            .is_some_and(|pull_request| holds(&pull_request.title))
        {
            return true;
        }
    }
    work.branch().is_some_and(holds)
        || work
            .worktree()
            .and_then(Path::file_name)
            .is_some_and(|name| holds(&name.to_string_lossy()))
}

/// Whether the Merged row stands for `work`: every merged pull request while
/// `merged_open` lists them beneath it, else those no pane shows.
pub(super) fn folds(work: &Work<'_>, merged_open: bool, shown: &dyn Fn(&Work<'_>) -> bool) -> bool {
    merged(work) && (merged_open || !shown(work))
}

/// The rows a list of `work` draws. With a `query`, already lowercased,
/// only the work it matches, the merged pull requests among it last, folded
/// or not. Otherwise, when many have merged in a long list, they fold into
/// one row after the rest, listed beneath it while `merged_open`. One that
/// `shown` says a pane shows stays listed above a closed fold, so its mark is
/// never folded away. A search and an open fold list `limit` merged ones;
/// what hasn't merged is always listed whole.
pub(crate) fn entries<'w>(
    work: &[Work<'w>],
    query: Option<&str>,
    merged_open: bool,
    limit: usize,
    shown: &dyn Fn(&Work<'_>) -> bool,
) -> Vec<Entry<'w>> {
    let listed = |work: Vec<Work<'w>>| work.into_iter().map(Entry::Work);
    if let Some(query) = query.filter(|query| !query.is_empty()) {
        let found = work.iter().copied().filter(|work| matches(work, query));
        let (merged, rest): (Vec<_>, Vec<_>) = found.partition(merged);
        return listed(rest).chain(paged(merged, limit, shown)).collect();
    }
    let (merged, rest): (Vec<_>, Vec<_>) = work.iter().copied().partition(merged);
    if merged.len() < FOLD_MERGED_AT || work.len() < FOLD_LIST_AT {
        return listed(work.to_vec()).collect();
    }
    // An open fold lists the shown one already; moving it out would only take
    // it from under the pointer that pressed it.
    let (kept, folded): (Vec<_>, Vec<_>) = merged
        .into_iter()
        .partition(|work| !folds(work, merged_open, shown));
    let mut entries: Vec<Entry<'w>> = listed(rest).chain(listed(kept)).collect();
    if !folded.is_empty() {
        entries.push(Entry::Merged {
            count: folded.len(),
            open: merged_open,
        });
    }
    if merged_open {
        entries.extend(paged(folded, limit, shown));
    }
    entries
}

/// The first `limit` of `merged`, any past them that `shown` says a pane
/// shows, so its mark stays in sight, and then a row for the rest.
fn paged<'w>(
    merged: Vec<Work<'w>>,
    limit: usize,
    shown: &dyn Fn(&Work<'_>) -> bool,
) -> impl Iterator<Item = Entry<'w>> {
    let (listed, rest): (Vec<_>, Vec<_>) = merged
        .into_iter()
        .enumerate()
        .partition(|(index, work)| *index < limit || shown(work));
    let more = rest.first().map(|(_, next)| Entry::More {
        next: *next,
        hidden: rest.len(),
    });
    listed
        .into_iter()
        .map(|(_, work)| Entry::Work(work))
        .chain(more)
}

/// `card`'s list of `entries`, the Work section's or the Mentioned
/// section's, then the list's notes when `with_note` asks for them. A row
/// is marked while `shown` says a pane shows its work. `openable` says
/// whether Projects lists a worktree, so its changes can be shown.
///
/// Every row is a [`list_row`](crate::ui_controls::list_row) on the shared
/// list grid.
pub(super) fn view<'a>(
    card: CardId,
    state: &State,
    choices: &Choices,
    entries: &[Entry<'_>],
    with_note: bool,
    shown: &dyn Fn(&Work<'_>) -> bool,
    openable: &dyn Fn(&Path) -> bool,
    files: &dyn Fn(&ConversationPullRequest) -> Option<u64>,
    reviewable: &dyn Fn(&GitHubRepoKey) -> bool,
    named_branch: &dyn Fn(&ConversationPullRequest) -> bool,
    candidate: &dyn Fn(&Path) -> Option<CandidateLink>,
) -> Vec<([u8; 32], Element<'a, Action>)> {
    let mut children = Vec::with_capacity(entries.len() + 2);
    let list = state.list.as_deref();
    for entry in entries {
        let item = match entry {
            Entry::Work(item) => item,
            Entry::Merged { count, open } => {
                children.push((
                    *blake3::hash(b"merged").as_bytes(),
                    merged_row(card, *count, *open),
                ));
                continue;
            }
            Entry::More { next, hidden } => {
                children.push((
                    *blake3::hash(b"more").as_bytes(),
                    more_row(card, *next, *hidden),
                ));
                continue;
            }
        };
        let row = item.pull_request();
        let checks = row.is_some_and(|row| state.checks_listed(choices, row));
        children.push((
            row_key(*item, b"row\0"),
            work_row(
                card,
                list,
                state.held_at,
                *item,
                shown(item),
                checks,
                openable,
                files,
                row.is_some_and(|row| reviewable(&row.repository)),
                row.is_some_and(named_branch),
                item.worktree().and_then(candidate),
            ),
        ));
        if let Some(row) = row.filter(|_| checks) {
            children.push((row_key(*item, b"checks\0"), check_rows(row)));
        }
    }
    if with_note && let Some(note) = list.and_then(note) {
        children.push((*blake3::hash(b"note").as_bytes(), note));
    }
    children
}

/// The glyph of a way to copy pull requests.
const fn copy_icon(format: CopyAs) -> Icon {
    match format {
        CopyAs::Branch => Icon::Branch,
        _ => Icon::Copy,
    }
}

/// The context menu copying the pull requests `copying` names in `card`'s
/// Work list, one entry for each way to copy them.
pub(crate) fn copy_menu(card: CardId, copying: Copying) -> Vec<widget::menu::Tree<Action>> {
    let menu: Vec<MenuEntry> = CopyAs::ALL
        .map(|format| MenuEntry {
            label: Cow::Borrowed(format.many()),
            icon: copy_icon(format),
            action: Action::CopyPullRequests {
                card,
                copying: copying.clone(),
                format: Some(format),
            },
            divided: false,
            within: None,
        })
        .into();
    menu_items(&menu)
}

/// The row `count` merged pull requests fold into, which lists them beneath
/// it while `open`, and copies them from its menu.
fn merged_row<'a>(card: CardId, count: usize, open: bool) -> Element<'a, Action> {
    let chevron = if open {
        Icon::ChevronDown
    } else {
        Icon::ChevronRight
    };
    let label = widget::row::with_children(vec![
        crate::ui_controls::fade_text("Merged").into(),
        crate::ui_controls::count_badge(count.to_string(), crate::ui_controls::CountTone::Neutral),
        iced::widget::Space::new().width(Length::Fill).into(),
    ])
    .spacing(space::XS)
    .align_y(Alignment::Center)
    .width(Length::Fill);
    let row = crate::ui_controls::list_row(None, "")
        .label(label)
        .icon_element(crate::ui_controls::pull_request_state_glyph(
            Some(crate::sidebar::WorktreePullRequestState::Merged),
            design::ROW_ICON_SIZE,
        ))
        .trailing(crate::ui_controls::passive_icon(
            chevron.handle(),
            design::COMPACT_ICON_SIZE,
        ))
        .name(format!(
            "{count} merged pull request{}, {}",
            if count == 1 { "" } else { "s" },
            if open { "shown" } else { "folded" }
        ))
        .dense()
        .on_press(Action::ToggleMerged(card));
    crate::interaction::context_menu_lazy(row, move || copy_menu(card, Copying::Merged))
}

/// The control ID of the row that lists more of `card`'s Work.
pub(super) fn more_id(card: CardId) -> widget::Id {
    card_control_id(card, "inspector.work.more")
}

/// The control ID of `work`'s row in `card`'s inspector.
pub(super) fn row_id(card: CardId, work: Work<'_>) -> widget::Id {
    let key = blake3::Hash::from(row_key(work, b"row\0"));
    card_control_id(card, &format!("inspector.work.{}", key.to_hex()))
}

/// The row that lists more merged pull requests, of the `hidden` not listed.
/// `next` is the first it lists, and takes its place.
fn more_row<'a>(card: CardId, next: Work<'_>, hidden: usize) -> Element<'a, Action> {
    let more = hidden.min(PAGE);
    crate::ui_controls::list_row(None, format!("Show {more} more"))
        .icon_element(crate::ui_controls::passive_icon(
            Icon::ChevronDown,
            design::COMPACT_ICON_SIZE,
        ))
        .name(format!(
            "Show {more} more merged pull request{}, of {hidden} not listed",
            if more == 1 { "" } else { "s" },
        ))
        .id(more_id(card))
        .dense()
        .on_press(Action::MoreWork {
            card,
            next: row_id(card, next),
        })
        .into()
}

/// Why the list may be incomplete or out of date, when it may be.
fn note<'a>(list: &ConversationPullRequests) -> Option<Element<'a, Action>> {
    let line = |text: String| {
        design::caption(text)
            .line_height(iced::widget::text::LineHeight::Absolute(
                list::caption_line().into(),
            ))
            .wrapping(iced::widget::text::Wrapping::Word)
            .width(Length::Fill)
    };
    let mut lines = Vec::new();
    if let Some(error) = &list.forge_error {
        lines.push(crate::interaction::tooltip(
            line("GitHub could not be read; states may be out of date.".to_owned()),
            error.clone(),
        ));
    }
    if let Some(coverage) = coverage_note(&list.transcript) {
        lines.push(line(coverage).into());
    }
    (!lines.is_empty()).then(|| {
        widget::container(widget::column::with_children(lines).width(Length::Fill))
            .padding([NOTE_PADDING, list::INSET])
            .into()
    })
}

/// Why the list may lack what the conversation did, when it couldn't be read.
/// How much of a long one was looked through is nothing a person acts on.
fn coverage_note(coverage: &TranscriptCoverage) -> Option<String> {
    match coverage {
        TranscriptCoverage::Unavailable { reason } => Some(reason.clone()),
        TranscriptCoverage::Complete
        | TranscriptCoverage::Partial
        | TranscriptCoverage::Empty { .. }
        | TranscriptCoverage::Pending
        | TranscriptCoverage::Unsupported => None,
    }
}

/// What a worktree's uncommitted changes are, for its mark's tooltip and its
/// row's accessible name: `4 uncommitted changes, +8 −17`. `None` while it
/// has none or its status is not read yet. The daemon's count includes
/// untracked files, which a worktree row in Projects may leave out.
fn uncommitted(worktree: &ConversationWorktree) -> Option<String> {
    let count = worktree.changed_paths.filter(|count| *count > 0)?;
    let lines = worktree.diff.map_or_else(String::new, |diff| {
        crate::repository::line_change_counts(Some(diff.additions), Some(diff.deletions))
    });
    Some(crate::ui_controls::uncommitted_label(
        u64::from(count),
        &lines,
    ))
}

/// How many files a row's second line counts, with what that count is in
/// words, for its tooltip and the row's accessible name.
fn files_said(count: u64, uncommitted: bool) -> String {
    let files = if count == 1 { "file" } else { "files" };
    if uncommitted {
        format!("{count} {files} with uncommitted changes")
    } else {
        format!("{count} {files} changed")
    }
}

/// What a pull request's number says on hover: its size, and how old its
/// state is while GitHub cannot be reached to refresh it. Once the state has
/// `lapsed`, the words for that say when it was confirmed instead.
fn pull_request_detail(
    list: Option<&ConversationPullRequests>,
    row: &ConversationPullRequest,
    lapsed: bool,
) -> Vec<String> {
    let mut detail = Vec::with_capacity(2);
    if let Some(diff) = row.diff {
        let lines =
            crate::repository::line_change_counts(Some(diff.additions), Some(diff.deletions));
        if !lines.is_empty() {
            detail.push(format!("{lines} lines in the pull request"));
        }
    }
    if !lapsed
        && let Some(list) = list
        && list.forge_error.is_some()
        && let Some(at) = row.observed_at_unix_ms
        && list.generated_at_unix_ms.saturating_sub(at) > STALE_AFTER_MS
    {
        detail.push(format!(
            "Last checked {}",
            crate::work_ui::ago(list.generated_at_unix_ms, at)
        ));
    }
    detail
}

/// How the worktree listed with an open pull request differs from it.
fn head_marks(
    row: &ConversationPullRequest,
    worktree: Option<&ConversationWorktree>,
) -> Vec<crate::ui_controls::HeadMark> {
    let open = row
        .pull_request
        .as_ref()
        .is_some_and(|pull_request| pull_request.state == crate::work::PullRequestState::Open);
    worktree
        .filter(|_| open)
        .and_then(|worktree| worktree.head_comparison)
        .map(crate::ui_controls::HeadMark::of)
        .unwrap_or_default()
}

/// An open pull request's checks and review as glyphs, as the board marks
/// them, after how its worktree differs from it, each with what it says in
/// words.
fn pull_request_marks<'a>(
    row: &ConversationPullRequest,
    worktree: Option<&ConversationWorktree>,
    confirmed: bool,
) -> Vec<(Element<'a, Action>, String)> {
    let mut marks = Vec::with_capacity(4);
    for mark in head_marks(row, worktree) {
        marks.push((
            mark.glyph(design::COMPACT_ICON_SIZE),
            mark.label().to_owned(),
        ));
    }
    let Some(pull_request) = row.pull_request.as_ref().filter(|pull_request| {
        confirmed && pull_request.state == crate::work::PullRequestState::Open
    }) else {
        return marks;
    };
    if let Some(checks) =
        crate::ui_controls::ChecksSummary::of(row.checks.iter().map(|check| check.state))
    {
        marks.push((
            crate::ui_controls::checks_glyph(&checks, design::COMPACT_ICON_SIZE),
            checks.name(),
        ));
    }
    if let Some(review) = pull_request.review {
        marks.push((
            crate::ui_controls::pull_request_review_glyph(review, design::COMPACT_ICON_SIZE),
            crate::ui_controls::review_label(review).to_owned(),
        ));
    }
    marks
}

/// What a row of the Work list draws and says.
///
/// The title takes the whole top line. A compact second line beneath it
/// gives, in order, the lines changed (`+added −removed`), a files glyph
/// with how many files, the status marks (checks, review, how the worktree
/// differs from the pull request), and, at the far end, the pull request's
/// number. A pull request counts its own changes; a lone worktree counts its
/// uncommitted ones. A row with none of these stays one dense line. Folders
/// and staleness details are on hover.
struct RowParts<'a> {
    glyph: Element<'a, Action>,
    name: String,
    /// The name read out: a pull request's adds its state and number, which
    /// its glyph and subtitle draw.
    spoken: String,
    /// Muted pull request number at the end of the second line, after its
    /// repository when that is not the conversation's.
    subtitle_number: Option<String>,
    /// Line counts (`+120 −30`) leading the second line when known.
    subtitle_diff: Option<String>,
    /// How many files the second line counts, and that count in words.
    files: Option<(u64, String)>,
    /// What the row's name says of the pull request beyond its marks: its
    /// size, and how old its state is.
    number_detail: Vec<String>,
    /// What the second line's counts say on hover: them in words and how old
    /// the pull request's state is, or the worktree's uncommitted changes in
    /// full.
    counts_tip: Option<String>,
    /// What the label says on hover: the worktree's folder, and who did the
    /// work when the chat itself did not.
    label_tip: Option<String>,
    /// Who did it, read out, when the chat itself did not.
    by_agent: Option<String>,
    /// Glyphs that give way to opening the pull request on hover.
    marks: Vec<(Element<'a, Action>, String)>,
    /// The worktree's uncommitted changes, read out.
    uncommitted: Option<String>,
    /// Whether they are marked on the second line, for a pull request's
    /// worktree, whose second line counts the pull request's changes rather
    /// than these.
    uncommitted_mark: bool,
    /// Said when the worktree is not in Projects, which its folder's
    /// tooltip explains.
    unlisted: Option<&'static str>,
}

impl RowParts<'_> {
    /// The row's accessible name, which says what pressing it does, what the
    /// row draws and what it shows on hover. `shown` says a pane shows its
    /// work already, and `on_github` that a press leaves for GitHub even so.
    fn described(&self, shown: bool, on_github: bool) -> String {
        let spoken = &self.spoken;
        let press = match (shown, on_github) {
            (true, false) => spoken.clone(),
            (_, true) => format!("Show {spoken} on GitHub"),
            (false, false) => format!("Show {spoken}"),
        };
        std::iter::once(press)
            .chain(shown.then(|| "shown in a pane".to_owned()))
            .chain(
                self.files
                    .as_ref()
                    .filter(|_| self.uncommitted_mark || self.uncommitted.is_none())
                    .map(|(_, said)| said.clone()),
            )
            .chain(self.marks.iter().map(|(_, said)| said.clone()))
            .chain(self.uncommitted.clone())
            .chain(self.unlisted.map(str::to_owned))
            .chain(self.number_detail.iter().cloned())
            .chain(self.by_agent.clone())
            .collect::<Vec<_>>()
            .join(", ")
    }
}

fn row_parts<'a>(
    list: Option<&ConversationPullRequests>,
    now: u64,
    work: Work<'_>,
    openable: &dyn Fn(&Path) -> bool,
    files: &dyn Fn(&ConversationPullRequest) -> Option<u64>,
) -> RowParts<'a> {
    // The changes of a worktree Projects doesn't list can't be shown; its
    // folder's tooltip says so.
    let folder = |path: &Path| {
        let shown = crate::ui_controls::display_path(path);
        if openable(path) {
            shown.into_owned()
        } else {
            format!("{shown}\nNot in Projects, so its changes are not shown here")
        }
    };
    let unlisted = |path: &Path| (!openable(path)).then_some("not in Projects");
    match work {
        Work::PullRequest { row, worktree } => {
            let last_state = row
                .pull_request
                .as_ref()
                .map(crate::sidebar::WorktreePullRequestState::from_work);
            // A state no recent read confirms is not shown as current, as
            // the chat's link to the pull request no longer shows it.
            let holds = crate::ui_controls::Holds::at(now, conversation_read_at(row));
            let evidence_holds = crate::ui_controls::Holds::at(now, conversation_evidence_at(row));
            let state = holds.shown(last_state);
            let evidence_confirmed = state.is_some_and(|state| evidence_holds.shows(state));
            let number = number_label(list, row);
            // Not yet known, a pull request is named by its number, which
            // the subtitle would only repeat. When its title is known, the
            // title takes the full top line and the number and LOC counts sit
            // on a muted second line beneath it.
            let (name, subtitle_number) = match &row.pull_request {
                Some(pull_request) => (pull_request.title.clone(), Some(number.clone())),
                None => (number.clone(), None),
            };
            let subtitle_diff = row.diff.and_then(|diff| {
                let counts = crate::repository::line_change_counts(
                    Some(diff.additions),
                    Some(diff.deletions),
                );
                (!counts.is_empty()).then_some(counts)
            });
            let spoken = match state {
                Some(state) => format!("{name}, {}, {number}", state.label().to_lowercase()),
                None if last_state.is_some() => {
                    format!(
                        "{name}, {}, {number}",
                        holds.lapsed_words_in_sentence(last_state)
                    )
                }
                None => format!("{name}, state unknown"),
            };
            // The branch, the folder and that an agent did the work are said
            // on hover of the name, and the pull request's size and staleness
            // on hover of its counts; a row without counts says them all on
            // its name. Each mark says its own, so no part of the row opens
            // two tooltips. The branch need not be the pull request's: a
            // rework of someone else's is on a branch of its own.
            let folder = worktree.map(|worktree| match &worktree.branch {
                Some(branch) => format!("Branch {branch}\n{}", folder(&worktree.path)),
                None => folder(&worktree.path),
            });
            let by_agent = (row.by_subagent)
                .then(|| chat_ui::relation_words(row.relation, true))
                .flatten();
            let about = folder.into_iter().chain(by_agent.clone());
            let lapsed = state.is_none() && last_state.is_some();
            let number_detail = pull_request_detail(list, row, lapsed);
            let files = files(row)
                .filter(|count| *count > 0)
                .map(|count| (count, files_said(count, false)));
            // `RowParts::described` says the files, and a lapsed state in its
            // own words, so neither is in `number_detail`.
            let tip_detail = files
                .iter()
                .map(|(_, said)| said.clone())
                .chain(number_detail.iter().cloned())
                .chain(lapsed.then(|| holds.lapsed_words(last_state)))
                .collect::<Vec<_>>();
            let joined = |tip: Vec<String>| (!tip.is_empty()).then(|| tip.join("\n"));
            let (label_tip, counts_tip) = if subtitle_diff.is_some() || files.is_some() {
                (joined(about.collect()), joined(tip_detail))
            } else {
                (joined(about.chain(tip_detail).collect()), None)
            };
            RowParts {
                // The row's spoken name already says the state, so the
                // glyph says it in words on hover only.
                glyph: crate::interaction::tooltip(
                    crate::ui_controls::pull_request_state_glyph(state, design::ROW_ICON_SIZE),
                    match state {
                        Some(_) => crate::ui_controls::reference_state_words(
                            crate::ui_controls::ReferenceKind::PullRequest,
                            state.map(Into::into),
                        ),
                        None if last_state.is_some() => holds.lapsed_words(last_state),
                        None => "Pull request status not read yet".to_owned(),
                    },
                ),
                name,
                spoken,
                subtitle_number,
                subtitle_diff,
                files,
                number_detail,
                counts_tip,
                label_tip,
                by_agent,
                marks: pull_request_marks(row, worktree, evidence_confirmed),
                uncommitted: worktree.and_then(uncommitted),
                uncommitted_mark: true,
                unlisted: worktree.and_then(|worktree| unlisted(&worktree.path)),
            }
        }
        Work::Worktree(worktree) => {
            let name = worktree_branch(worktree);
            let changed = worktree.changed_paths.filter(|count| *count > 0);
            let subtitle_diff = worktree
                .diff
                .filter(|_| changed.is_some())
                .and_then(|diff| {
                    let counts = crate::repository::line_change_counts(
                        Some(diff.additions),
                        Some(diff.deletions),
                    );
                    (!counts.is_empty()).then_some(counts)
                });
            RowParts {
                glyph: crate::ui_controls::passive_icon(
                    crate::sidebar::worktree_icon(),
                    design::ROW_ICON_SIZE,
                ),
                spoken: name.clone(),
                name,
                subtitle_number: None,
                subtitle_diff,
                files: changed.map(|count| (u64::from(count), files_said(u64::from(count), true))),
                number_detail: Vec::new(),
                counts_tip: uncommitted(worktree),
                label_tip: Some(folder(&worktree.path)),
                by_agent: None,
                marks: Vec::new(),
                uncommitted: uncommitted(worktree),
                uncommitted_mark: false,
                unlisted: unlisted(&worktree.path),
            }
        }
    }
}

/// A row that opens its work: a pull request in its pane when `review` says
/// this window can show it there, else on GitHub, and a worktree's changes
/// in an editor. It is marked while `shown` says a pane shows that work, and
/// `checks` says its checks are listed beneath it.
fn work_row<'a>(
    card: CardId,
    list: Option<&ConversationPullRequests>,
    now: u64,
    work: Work<'_>,
    shown: bool,
    checks: bool,
    openable: &dyn Fn(&Path) -> bool,
    files: &dyn Fn(&ConversationPullRequest) -> Option<u64>,
    review: bool,
    named_branch: bool,
    candidate: Option<CandidateLink>,
) -> Element<'a, Action> {
    let mut parts = row_parts(list, now, work, openable, files);
    // A candidate filed from the row's worktree is marked at rest and
    // opened from the row's hover actions or its menu.
    if let Some(candidate) = &candidate {
        parts.marks.push(candidate.mark());
    }
    let described = parts.described(shown, work.pull_request().is_some() && !review);
    let RowParts {
        glyph,
        name,
        subtitle_number,
        subtitle_diff,
        files,
        counts_tip,
        label_tip,
        marks,
        uncommitted,
        uncommitted_mark,
        ..
    } = parts;
    let label = tipped(crate::ui_controls::row_label(name), label_tip);
    // A pull request's worktree marks its uncommitted changes after the
    // pull request's own marks, left of the number, so hover actions never
    // cover it.
    let mut marks = marks;
    if let Some(said) = uncommitted.filter(|_| uncommitted_mark) {
        marks.push((
            crate::ui_controls::uncommitted_glyph(said.clone(), design::COMPACT_ICON_SIZE),
            said,
        ));
    }
    let subtitle = subtitle(subtitle_diff, files, counts_tip, marks, subtitle_number);
    let press = match work {
        Work::PullRequest { row, .. } => open(row, false),
        Work::Worktree(worktree) => Some(Action::OpenChanges {
            card,
            path: worktree.path.clone(),
        }),
    };
    let mut row = crate::ui_controls::list_row(None, "")
        .label(label)
        .icon_element(glyph)
        .name(described)
        .id(row_id(card, work))
        .selected(shown)
        .dense()
        .on_press_maybe(press);
    if let Some(subtitle) = subtitle {
        row = row.caption_element(subtitle);
    }
    let opens = work.pull_request().and_then(|row| {
        let browser = Url::parse(&row.url()).ok()?;
        Some((
            row.number,
            review.then(|| open(row, true)).flatten(),
            browser,
        ))
    });
    let region = crate::ui_controls::hover_reveal::Region::new();
    let mut actions: Vec<Element<'a, Action>> = Vec::with_capacity(4);
    if let Some(pr) = work.pull_request().filter(|row| lists_checks(row, now)) {
        let (icon, label) = if checks {
            (Icon::ChevronUp, format!("Hide checks for #{}", pr.number))
        } else {
            (Icon::ChevronDown, format!("Show checks for #{}", pr.number))
        };
        actions.push(
            crate::ui_controls::icon_button(icon, label)
                .dense()
                .on_press(Action::ToggleChecks {
                    card,
                    key: key_of(pr),
                })
                .into(),
        );
    }
    if let Some(candidate) = &candidate {
        actions.push(
            crate::ui_controls::icon_button(
                Icon::DraftPullRequest,
                format!("Open candidate {}", candidate.title),
            )
            .dense()
            .on_press(Action::OpenCandidate(candidate.id))
            .into(),
        );
    }
    if let Some(row) = work.pull_request().filter(|row| offers_merging(row)) {
        actions.push(
            crate::ui_controls::icon_button(
                Icon::MergedPullRequest,
                format!("Merge #{}", row.number),
            )
            .dense()
            .on_press(Action::Merge(asked_to_merge(row)))
            .into(),
        );
    }
    if let Some((number, reviewing, browser)) = opens {
        if let Some(reviewing) = reviewing {
            actions.push(
                crate::ui_controls::icon_button(Icon::PullRequest, open_label(number, true))
                    .dense()
                    .on_press(reviewing)
                    .into(),
            );
        }
        actions.push(
            crate::ui_controls::icon_button(Icon::PopOut, open_label(number, false))
                .dense()
                .on_press(Action::OpenInBrowser(browser))
                .into(),
        );
    }
    let revealing = !actions.is_empty();
    if revealing {
        row = row.hover_actions(
            widget::row::with_children(actions)
                .spacing(space::XXS)
                .align_y(Alignment::Center),
            &region,
            crate::app::pane_inspector::inspector_ground,
        );
    }
    let row: Element<'a, Action> = row.into();
    let row = if revealing {
        crate::ui_controls::hover_reveal::region(row, &region)
    } else {
        row
    };
    let menu = menu_entries(
        card,
        work,
        work.worktree().is_some_and(openable),
        review,
        named_branch,
        candidate.map(|candidate| candidate.id),
        crate::device::selected().map(|device| device.name.as_str()),
    );
    crate::interaction::context_menu_lazy(row, move || menu_items(&menu))
}

/// `menu` as the context menu draws it, each run of entries `within` one
/// submenu gathered into it.
fn menu_items(menu: &[MenuEntry]) -> Vec<widget::menu::Tree<Action>> {
    fn button(entry: &MenuEntry) -> widget::menu::Item<MenuAction<'_>, String> {
        widget::menu::Item::Button(
            entry.label.clone().into_owned(),
            Some(entry.icon.handle()),
            MenuAction(&entry.action),
        )
    }
    let mut entries = Vec::with_capacity(menu.len() + 1);
    let mut rest = menu;
    while let Some(entry) = rest.first() {
        if entry.divided {
            entries.push(widget::menu::Item::Divider);
        }
        let Some(folder) = entry.within else {
            entries.push(button(entry));
            rest = &rest[1..];
            continue;
        };
        let inside = rest
            .iter()
            .take_while(|entry| entry.within == Some(folder))
            .count();
        entries.push(widget::menu::Item::Folder(
            folder.to_owned(),
            rest[..inside].iter().map(button).collect(),
        ));
        rest = &rest[inside..];
    }
    widget::menu::items(&HashMap::new(), entries)
}

/// `element`, saying `tip` on hover when there is one.
fn tipped<'a>(element: impl Into<Element<'a, Action>>, tip: Option<String>) -> Element<'a, Action> {
    match tip {
        Some(tip) => crate::interaction::tooltip(element, tip),
        None => element.into(),
    }
}

/// A Work row's second line: the lines changed and the files glyph and
/// count, which say `tip` on hover, the status marks, each with a tooltip of
/// its own, then, pushed to the far end, the pull request's number. `None`
/// when there is nothing to put on it.
fn subtitle<'a>(
    diff: Option<String>,
    files: Option<(u64, String)>,
    tip: Option<String>,
    marks: Vec<(Element<'a, Action>, String)>,
    number: Option<String>,
) -> Option<Element<'a, Action>> {
    if diff.is_none() && files.is_none() && marks.is_empty() && number.is_none() {
        return None;
    }
    let mut counts: Vec<Element<'a, Action>> = Vec::with_capacity(2);
    if let Some(diff) = diff {
        counts.push(crate::ui_controls::change_counts(&diff));
    }
    if let Some((count, _)) = files {
        counts.push(
            widget::row::with_children(vec![
                crate::ui_controls::passive_icon(Icon::Files.handle(), design::COMPACT_ICON_SIZE),
                crate::ui_controls::FadeText::caption(count.to_string())
                    .whole()
                    .into(),
            ])
            .spacing(space::XXS)
            .align_y(Alignment::Center)
            .into(),
        );
    }
    let mut line: Vec<Element<'a, Action>> = Vec::with_capacity(marks.len() + 3);
    if !counts.is_empty() {
        let counts = widget::row::with_children(counts)
            .spacing(space::S)
            .align_y(Alignment::Center);
        line.push(tipped(counts, tip));
    }
    line.extend(marks.into_iter().map(|(mark, _)| mark));
    line.push(iced::widget::Space::new().width(Length::Fill).into());
    if let Some(number) = number {
        line.push(
            crate::ui_controls::FadeText::caption(number)
                .line_height(iced::widget::text::LineHeight::Absolute(
                    list::caption_line().into(),
                ))
                .whole()
                .into(),
        );
    }
    Some(
        widget::row::with_children(line)
            .spacing(space::S)
            .align_y(Alignment::Center)
            .width(Length::Fill)
            .into(),
    )
}

/// What opening a pull request from its row does, said on its button.
fn open_label(number: u64, review: bool) -> String {
    if review {
        format!("Review #{number}")
    } else {
        format!("Open #{number} in browser")
    }
}

/// The candidate filed from a row's worktree, as the row marks and opens it.
#[derive(Debug, Clone)]
pub(crate) struct CandidateLink {
    pub id: crate::candidates::CandidateId,
    pub title: String,
    state: crate::candidates::State,
}

impl CandidateLink {
    pub(crate) fn of(candidate: &crate::candidates::Candidate) -> Self {
        Self {
            id: candidate.id,
            title: candidate.title.clone(),
            state: candidate.state.clone(),
        }
    }

    /// Its state's glyph, in its state's colour, and what it says.
    fn mark<'a>(&self) -> (Element<'a, Action>, String) {
        let (icon, color, state) = crate::candidates_ui::state_look(&self.state);
        let glyph = widget::icon(icon.handle())
            .size(design::COMPACT_ICON_SIZE)
            .class(cosmic::theme::Svg::Custom(std::rc::Rc::new(move |theme| {
                widget::svg::Style {
                    color: Some(color(theme)),
                }
            })));
        let said = format!("{state} candidate: {}", self.title);
        (crate::interaction::tooltip(glyph, said.clone()), said)
    }
}

/// One entry of a Work row's context menu.
struct MenuEntry {
    label: Cow<'static, str>,
    icon: Icon,
    action: Action,
    /// Whether a rule sets it apart from the entries above it.
    divided: bool,
    /// The submenu it is in, which the entries beside it that name the same
    /// one share.
    within: Option<&'static str>,
}

/// A menu entry's action, which the menu turns into its message as it is
/// built. Entries are told apart by where they are, not by what they do.
#[derive(Clone, Copy)]
struct MenuAction<'a>(&'a Action);

impl PartialEq for MenuAction<'_> {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self.0, other.0)
    }
}

impl Eq for MenuAction<'_> {}

impl widget::menu::Action for MenuAction<'_> {
    type Message = Action;

    fn message(&self) -> Action {
        self.0.clone()
    }
}

/// What right-clicking a Work row offers: opening the candidate filed from
/// its worktree, opening and linking its pull request, then showing the
/// changes in its worktree, when `openable` says they can be, and copying
/// and opening that. Only what the row has is offered: no worktree entries
/// for a pull request checked out nowhere here, and no branch to copy from
/// a detached head, or for a pull request whose branch neither its worktree
/// nor GitHub has named, which `named_branch` says. In a window on
/// `device`, the worktree is on that device, so its folder opens in the
/// device's files rather than in this computer's file manager.
fn menu_entries(
    card: CardId,
    work: Work<'_>,
    openable: bool,
    review: bool,
    named_branch: bool,
    candidate: Option<crate::candidates::CandidateId>,
    device: Option<&str>,
) -> Vec<MenuEntry> {
    let item = |label: &'static str, icon, action| MenuEntry {
        label: Cow::Borrowed(label),
        icon,
        action,
        divided: false,
        within: None,
    };
    let mut entries = Vec::with_capacity(8);
    if let Some(id) = candidate {
        entries.push(item(
            "Open candidate",
            Icon::DraftPullRequest,
            Action::OpenCandidate(id),
        ));
    }
    if let Some(row) = work.pull_request() {
        if review && let Some(opening) = open(row, true) {
            entries.push(item("Review pull request", Icon::PullRequest, opening));
        }
        if offers_merging(row) {
            entries.push(item(
                "Merge pull request",
                Icon::MergedPullRequest,
                Action::Merge(asked_to_merge(row)),
            ));
        }
        if let Ok(url) = Url::parse(&row.url()) {
            entries.push(item(
                "Open in browser",
                Icon::PopOut,
                Action::OpenInBrowser(url),
            ));
        }
        // Each way to copy it, its branch among them once it has one, in
        // one submenu.
        let branch = named_branch || work.branch().is_some();
        let formats = CopyAs::ALL
            .into_iter()
            .filter(|format| branch || *format != CopyAs::Branch);
        entries.extend(formats.map(|format| MenuEntry {
            within: Some("Copy"),
            ..item(
                format.one(),
                copy_icon(format),
                Action::CopyPullRequests {
                    card,
                    copying: Copying::One(key_of(row)),
                    format: Some(format),
                },
            )
        }));
    }
    if let Some(path) = work.worktree() {
        let above = entries.len();
        if openable {
            entries.push(item(
                "View changes",
                Icon::Diff,
                Action::OpenChanges {
                    card,
                    path: path.to_path_buf(),
                },
            ));
        }
        if let Some(branch) = work.branch().filter(|_| work.pull_request().is_none()) {
            entries.push(item(
                "Copy branch",
                Icon::Branch,
                Action::Copy {
                    text: branch.to_owned(),
                    notice: format!("Copied branch {branch}"),
                },
            ));
        }
        entries.push(item(
            "Copy path",
            Icon::CopyPath,
            Action::Copy {
                text: path.display().to_string(),
                notice: "Copied the worktree's path".into(),
            },
        ));
        entries.push(MenuEntry {
            label: device.map_or(Cow::Borrowed("Show in file manager"), |device| {
                Cow::Owned(format!("Browse files on {device}"))
            }),
            icon: Icon::OpenFolder,
            action: Action::OpenFolder(path.to_path_buf()),
            divided: false,
            within: None,
        });
        entries[above].divided = above > 0;
    }
    entries
}

/// Whether `row`'s checks and review evidence still hold at `now`.
fn row_evidence_confirmed(row: &ConversationPullRequest, now: u64) -> bool {
    let Some(pr) = row.pull_request.as_ref() else {
        return false;
    };
    let last_state = crate::sidebar::WorktreePullRequestState::from_work(pr);
    let state_holds = crate::ui_controls::Holds::at(now, conversation_read_at(row));
    let evidence_holds = crate::ui_controls::Holds::at(now, conversation_evidence_at(row));
    state_holds.shows(last_state) && evidence_holds.shows(last_state)
}

/// What pressing Merge on `row` asks for: the pull request as the row knows it.
fn asked_to_merge(row: &ConversationPullRequest) -> crate::github::merging::Asked {
    crate::github::merging::Asked {
        pull_request: key_of(row),
        shown: row
            .pull_request
            .as_ref()
            .map(|pull_request| pull_request.head_oid.clone())
            .filter(|head| !head.is_empty()),
    }
}

/// Whether there is a merge to offer: of an open pull request that is no
/// draft, as far as the row knows. What else holds it back is said once asked.
fn offers_merging(row: &ConversationPullRequest) -> bool {
    row.pull_request.as_ref().is_some_and(|pull_request| {
        pull_request.state == crate::work::PullRequestState::Open && !pull_request.draft
    })
}

/// Whether `row` can list its checks: only an open pull request's
/// confirmed checks still matter.
fn lists_checks(row: &ConversationPullRequest, now: u64) -> bool {
    !row.checks.is_empty()
        && row
            .pull_request
            .as_ref()
            .is_some_and(|pull_request| pull_request.state == crate::work::PullRequestState::Open)
        && row_evidence_confirmed(row, now)
}

/// `row`'s checks, the ones most in need of attention first, as rows of
/// their own. They hang from the row's label column, so they read as
/// belonging to it.
fn check_rows<'a>(row: &ConversationPullRequest) -> Element<'a, Action> {
    let mut checks: Vec<&Check> = row.checks.iter().collect();
    checks.sort_by_key(|check| check.state);
    let mut rows: Vec<Element<'a, Action>> = checks
        .iter()
        .take(CHECKS_SHOWN)
        .map(|check| {
            crate::ui_controls::list_row(None, check.name.clone())
                .icon_element(tinted_icon(crate::ui_controls::check_state_look(
                    check.state,
                )))
                .name(format!(
                    "Open the {} check, {}",
                    check.name,
                    crate::ui_controls::check_state_label(check.state)
                ))
                .dense()
                .on_press_maybe(Url::parse(&check.url).ok().map(Action::OpenCheck))
                .into()
        })
        .collect();
    if checks.len() > CHECKS_SHOWN {
        let more = checks.len() - CHECKS_SHOWN;
        rows.push(
            crate::ui_controls::list_row(Some(Icon::PopOut), format!("{more} more on GitHub"))
                .name(format!("Open all {} checks on GitHub", checks.len()))
                .dense()
                .on_press_maybe(
                    Url::parse(&format!("{}/checks", row.url()))
                        .ok()
                        .map(Action::OpenCheck),
                )
                .into(),
        );
    }
    widget::container(widget::column::with_children(rows).width(Length::Fill))
        .padding(Padding {
            left: list::ICON + list::GAP,
            ..Padding::ZERO
        })
        .width(Length::Fill)
        .into()
}

/// Whether the row's pull request is in the conversation's own repository.
fn own_repository(list: Option<&ConversationPullRequests>, row: &ConversationPullRequest) -> bool {
    list.and_then(|list| list.repository.as_ref())
        .is_some_and(|own| own.same_repository(&row.repository))
}

/// The number a row's pull request goes by: `#12`, after its repository
/// when that is not the conversation's.
fn number_label(list: Option<&ConversationPullRequests>, row: &ConversationPullRequest) -> String {
    if own_repository(list, row) {
        format!("#{}", row.number)
    } else {
        format!("{}#{}", repository_label(&row.repository), row.number)
    }
}

/// `owner/repo` on github.com, with the host only when it is another one.
fn repository_label(repository: &GitHubRepoKey) -> String {
    if repository.host == "github.com" && repository.port.is_none() {
        format!("{}/{}", repository.owner, repository.name)
    } else {
        repository.gh_selector()
    }
}

/// Opening the row's pull request, or its `changes`, where the settings send
/// pull requests.
fn open(row: &ConversationPullRequest, changes: bool) -> Option<Action> {
    Url::parse(&row.url()).ok().map(|url| Action::Open {
        repository: row.repository.clone(),
        number: row.number,
        url,
        changes,
    })
}

/// A check's glyph in its tone, for a row that names it itself.
fn tinted_icon<'a>((icon, tone): (Icon, fn(&cosmic::Theme) -> iced::Color)) -> Element<'a, Action> {
    widget::icon(icon.handle())
        .size(design::COMPACT_ICON_SIZE)
        .class(cosmic::theme::Svg::Custom(std::rc::Rc::new(move |theme| {
            iced::widget::svg::Style {
                color: Some(tone(theme)),
            }
        })))
        .into()
}

#[cfg(test)]
mod tests;
