//! The work the inspected conversation did: the pull requests it worked on
//! and the worktrees it edited, as the daemon infers them from its transcript
//! and keeps current with GitHub, and the pull requests it only mentioned.
//!
//! Each piece of work is one row. Choosing a row makes it what the
//! inspector's changes and files show, so they always belong to a named
//! piece of work rather than to whichever card happens to be focused.
//!
//! A chat pane's inspector keeps one [`State`] for the pane's conversation.

use super::*;
use crate::design::list;
use crate::pull_request_observations::Observations;
use crate::work::{
    Check, ConversationPullRequest, ConversationPullRequests, ConversationWorktree,
    TranscriptCoverage,
};
use cagents_ui_transcript::chat_ui::pull_request_links::{
    conversation_evidence_at, conversation_read_at,
};
use cagents_work_client as work_client;
use cosmic::iced::futures::SinkExt;

/// A chosen pull request lists this many of its checks, the ones most in
/// need of attention first, before pointing at the rest on GitHub.
const CHECKS_SHOWN: usize = 6;
/// While GitHub cannot be reached, a row checked longer ago than this says
/// when it was.
const STALE_AFTER_MS: u64 = 5 * 60 * 1000;
/// How long the Work rows keep their order once sorted by when each last
/// changed. An agent editing two worktrees by turns would otherwise swap
/// them on every edit; at most once a minute, a row the user is about to
/// press stays where it is.
const RESORT_AFTER_MS: u64 = 60 * 1000;

/// A piece of work the inspector can show the changes and files of.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkKey {
    PullRequest {
        repository: GitHubRepoKey,
        number: u64,
    },
    Worktree(PathBuf),
}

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
    /// The worktree the conversation runs in, listed when nothing else it
    /// worked on is checked out, so its changes stay a click away.
    Here(&'a Path),
}

impl<'a> Work<'a> {
    pub(crate) fn key(&self) -> WorkKey {
        match self {
            Self::PullRequest { row, .. } => WorkKey::PullRequest {
                repository: row.repository.clone(),
                number: row.number,
            },
            Self::Worktree(worktree) => WorkKey::Worktree(worktree.path.clone()),
            Self::Here(path) => WorkKey::Worktree(path.to_path_buf()),
        }
    }

    pub(crate) fn is(&self, key: &WorkKey) -> bool {
        match (self, key) {
            (Self::PullRequest { row, .. }, WorkKey::PullRequest { repository, number }) => {
                row.number == *number && row.repository.same_repository(repository)
            }
            (Self::Worktree(_) | Self::Here(_), WorkKey::Worktree(path)) => {
                self.worktree() == Some(path.as_path())
            }
            _ => false,
        }
    }

    /// The local worktree its changes and files are read from.
    pub(crate) fn worktree(self) -> Option<&'a Path> {
        match self {
            Self::PullRequest { worktree, .. } => worktree.map(|worktree| worktree.path.as_path()),
            Self::Worktree(worktree) => Some(&worktree.path),
            Self::Here(path) => Some(path),
        }
    }

    /// The branch checked out in its worktree, when it has one here.
    pub(crate) fn branch(self) -> Option<&'a str> {
        match self {
            Self::PullRequest { worktree, .. } => worktree?.branch.as_deref(),
            Self::Worktree(worktree) => worktree.branch.as_deref(),
            Self::Here(_) => None,
        }
    }

    /// The pull request it is, when it is one.
    pub(crate) fn pull_request(self) -> Option<&'a ConversationPullRequest> {
        match self {
            Self::PullRequest { row, .. } => Some(row),
            Self::Worktree(_) | Self::Here(_) => None,
        }
    }

    /// What its changes are called in the inspector: the branch they are
    /// on, or the pull request when it has no worktree here.
    pub(crate) fn scope_label(&self) -> String {
        match self {
            Self::PullRequest {
                worktree: Some(worktree),
                ..
            }
            | Self::Worktree(worktree) => worktree_branch(worktree),
            Self::PullRequest { row, .. } => format!("#{}", row.number),
            Self::Here(path) => path
                .file_name()
                .map_or_else(String::new, |name| name.to_string_lossy().into_owned()),
        }
    }
}

fn worktree_branch(worktree: &ConversationWorktree) -> String {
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
    /// What the daemon listed.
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
    /// The fallback scope when the conversation's worktree is unavailable.
    /// The file and change panels follow this work's identity across sorts.
    default_work: Option<Slot>,
    /// When the rows were last sorted, by the daemon's clock, which each
    /// list is dated by; `None` before any were shown.
    sorted_at_unix_ms: Option<u64>,
    /// How many rows the Work section lists, counted once per list rather
    /// than on every frame that shows it.
    work_count: usize,
    /// The moment its pull requests' states were last held to, by the rule
    /// the chat's links follow (see [`State::hold_pull_requests`]).
    held_at: u64,
    /// Cached next lapse timestamp for `self.list` at `self.held_at`:
    /// `None` before computed or after `self.list` changes; `Some(None)` when
    /// no listed pull request can still lapse.
    lapses_at: Option<Option<u64>>,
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

/// The work the user chose to show in each conversation they chose any in,
/// so returning to one shows what they left it showing, in whichever pane
/// shows it; until then an inspector shows the work where the conversation
/// runs. Every pane's inspector shares one, so a pane that closes, or a
/// conversation reopened in another pane, loses nothing chosen in it.
#[derive(Debug, Default)]
pub struct Choices(HashMap<TerminalId, Chosen>);

/// Whether `list` comes from a transcript not yet read, and so says nothing
/// about the conversation's work.
fn unread(list: &ConversationPullRequests) -> bool {
    list.transcript == TranscriptCoverage::Pending
        && list.pull_requests.is_empty()
        && list.worktrees.is_empty()
}

/// Work the user chose, and whether its details are unfolded beneath it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Chosen {
    key: WorkKey,
    details: bool,
}

impl State {
    pub(super) fn update(&mut self, watch: Watch, seen: &Observations) {
        match watch {
            Watch::Listed {
                conversation,
                revision,
                list,
                first,
            } => {
                if self.conversation != Some(conversation) || (!first && revision <= self.revision)
                {
                    return;
                }
                self.revision = revision;
                // A daemon that has only begun reading the conversation
                // again, as after it restarts, names nothing yet. The list
                // already held stays until that read says otherwise, so its
                // Work section doesn't vanish for a read and come back.
                if unread(&list) && self.list.is_some() {
                    return;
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
                tracing::debug!(%conversation, %error, "conversation pull requests unavailable")
            }
        }
    }

    /// Shows the list's pull requests as the newest read the window has seen,
    /// and returns the conversation when that changed the list.
    pub(super) fn show_pull_requests(&mut self, seen: &Observations) -> Option<TerminalId> {
        let shown = seen.show_conversation(self.listed.as_ref()?);
        let changed = self.list.as_ref() != Some(&shown);
        self.list = Some(shown);
        self.lapses_at = None;
        self.work_count = self.count_work();
        changed.then_some(self.conversation).flatten()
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
    /// last. `here` is the worktree the conversation runs in,
    /// listed when none of the work is in a worktree Projects lists, which
    /// `openable` says, so its changes stay a click away.
    pub(crate) fn work<'a>(
        &'a self,
        here: Option<&'a Path>,
        openable: &dyn Fn(&Path) -> bool,
    ) -> Vec<Work<'a>> {
        #[cfg(test)]
        WORK_BUILDS.with(|builds| builds.set(builds.get() + 1));
        let mut work = self.listed_work(here, openable);
        work.sort_by_cached_key(|work| {
            self.slots
                .iter()
                .position(|slot| slot.names(work))
                .unwrap_or(usize::MAX)
        });
        work
    }

    /// The work the inspector shows: the one chosen while it is listed in
    /// `work` or `mentioned`, else the one of `work` where the conversation
    /// runs, else the fallback work. A mention is shown only once chosen.
    pub(crate) fn shown<'w>(
        &self,
        choices: &Choices,
        work: &'w [Work<'w>],
        mentioned: &'w [Work<'w>],
        here: Option<&Path>,
        openable: &dyn Fn(&Path) -> bool,
    ) -> Option<Work<'w>> {
        self.chosen(choices)
            .and_then(|chosen| {
                work.iter()
                    .chain(mentioned)
                    .find(|work| work.is(&chosen.key))
            })
            .or_else(|| {
                here.and_then(|here| work.iter().find(|work| work.worktree() == Some(here)))
            })
            .or_else(|| self.default_shown(work, openable))
            .copied()
    }

    /// Prefer a checkout that can be opened and retain the current fallback
    /// within that set while it is still listed.
    fn default_shown<'w>(
        &self,
        work: &'w [Work<'w>],
        openable: &dyn Fn(&Path) -> bool,
    ) -> Option<&'w Work<'w>> {
        let current = self
            .default_work
            .as_ref()
            .and_then(|slot| work.iter().find(|work| slot.names(work)));
        let checked_out = |work: &Work<'_>| work.worktree().is_some_and(openable);
        current
            .filter(|work| checked_out(work))
            .or_else(|| work.iter().find(|work| checked_out(work)))
            .or(current)
            .or_else(|| work.first())
    }

    /// The work the latest list names, as the daemon orders it: pull
    /// requests first, then the worktrees none of them heads, then `here`
    /// when none of those is in a worktree `openable` says Projects lists.
    fn listed_work<'a>(
        &'a self,
        here: Option<&'a Path>,
        openable: &dyn Fn(&Path) -> bool,
    ) -> Vec<Work<'a>> {
        let mut work: Vec<Work<'_>> = self
            .rows()
            .iter()
            .filter(|row| row.relation.worked_on())
            .map(|row| Work::PullRequest {
                row,
                worktree: self.worktree_of(row),
            })
            .collect();
        work.extend(self.worktrees_alone().map(Work::Worktree));
        if let Some(here) = here
            && !work.is_empty()
            && !work
                .iter()
                .any(|work| work.worktree().is_some_and(openable))
        {
            work.push(Work::Here(here));
        }
        work
    }

    /// Fits the latest list, with `here` and `openable` as [`Self::work`]
    /// takes them, into the rows shown.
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
    pub(super) fn place(&mut self, here: Option<&Path>, openable: &dyn Fn(&Path) -> bool) {
        let now = self
            .list
            .as_deref()
            .map_or(0, |list| list.generated_at_unix_ms);
        let mut listed = self.listed_work(here, openable);
        let due = self
            .sorted_at_unix_ms
            .is_none_or(|at| now.saturating_sub(at) >= RESORT_AFTER_MS);
        let default_work = self.default_shown(&listed, openable).map(Slot::of);
        let sort = self.slots.is_empty() || due;
        if sort {
            // Stable, so work with the same time, or none, keeps the
            // daemon's order.
            listed.sort_by_cached_key(|work| std::cmp::Reverse(changed_at(work)));
        }
        let listed: Vec<Slot> = listed.iter().map(Slot::of).collect();
        self.default_work = default_work;
        if sort {
            self.slots = listed;
            self.sorted_at_unix_ms = (!self.slots.is_empty()).then_some(now);
            return;
        }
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
        let mut next = self.slots.len();
        let mut placed: Vec<(usize, Slot)> = listed
            .into_iter()
            .enumerate()
            .map(|(index, slot)| {
                let place = owners
                    .iter()
                    .position(|owner| *owner == Some(index))
                    .unwrap_or_else(|| {
                        next += 1;
                        next - 1
                    });
                (place, slot)
            })
            .collect();
        // Stable, so new work keeps the daemon's order among itself.
        placed.sort_by_key(|(place, _)| *place);
        self.slots = placed.into_iter().map(|(_, slot)| slot).collect();
    }

    fn chosen<'c>(&self, choices: &'c Choices) -> Option<&'c Chosen> {
        choices.0.get(&self.conversation?)
    }

    /// Chooses `key` to show, unfolding its details when it was not already
    /// chosen. When `toggle` is set and `key` is already chosen and shown,
    /// folds or unfolds its details instead; otherwise preserves the row's
    /// current details state so reopening a review never unexpectedly flips
    /// hidden checks back open.
    pub(super) fn choose(&self, choices: &mut Choices, key: WorkKey, toggle: bool) -> bool {
        let Some(conversation) = self.conversation else {
            return false;
        };
        let folds = toggle && self.has_details(&key);
        match choices.0.get_mut(&conversation) {
            Some(chosen) if chosen.key == key && folds => {
                chosen.details = !chosen.details;
                chosen.details
            }
            Some(chosen) if chosen.key == key => chosen.details,
            _ => {
                choices
                    .0
                    .insert(conversation, Chosen { key, details: true });
                true
            }
        }
    }

    /// Folds or unfolds `key`'s checks beneath its Work row independently of
    /// opening the review pane.
    pub(super) fn toggle_details(&self, choices: &mut Choices, key: WorkKey) -> bool {
        let Some(conversation) = self.conversation else {
            return false;
        };
        if !self.has_details(&key) {
            return false;
        }
        match choices.0.get_mut(&conversation) {
            Some(chosen) if chosen.key == key => {
                chosen.details = !chosen.details;
                chosen.details
            }
            _ => {
                choices
                    .0
                    .insert(conversation, Chosen { key, details: true });
                true
            }
        }
    }

    /// Whether the work `key` names lists details beneath its row when
    /// chosen: an open pull request's checks.
    fn has_details(&self, key: &WorkKey) -> bool {
        let WorkKey::PullRequest { repository, number } = key else {
            return false;
        };
        self.rows().iter().any(|row| {
            row.number == *number
                && row.repository.same_repository(repository)
                && lists_checks(row, self.held_at)
        })
    }

    /// Whether `work` was chosen and its details are unfolded. Work shown
    /// only because the conversation runs there stays folded.
    fn details_open(&self, choices: &Choices, work: Work<'_>) -> bool {
        self.chosen(choices)
            .is_some_and(|chosen| chosen.details && work.is(&chosen.key))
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

    /// The edited worktree whose branch `row` heads, shown on the row.
    fn worktree_of(&self, row: &ConversationPullRequest) -> Option<&ConversationWorktree> {
        let list = self.list.as_deref()?;
        if !row.relation.worked_on()
            || !list
                .repository
                .as_ref()
                .is_some_and(|repository| repository.same_repository(&row.repository))
        {
            return None;
        }
        list.worktrees
            .iter()
            .find(|worktree| worktree.pull_request == Some(row.number))
    }

    /// The edited worktrees no listed row shows: those whose branch heads
    /// no pull request the conversation worked on.
    pub(super) fn worktrees_alone(&self) -> impl Iterator<Item = &ConversationWorktree> + '_ {
        let shown = self
            .rows()
            .iter()
            .filter_map(|row| self.worktree_of(row))
            .map(|worktree| worktree.path.as_path())
            .collect::<Vec<_>>();
        self.worktrees()
            .iter()
            .filter(move |worktree| !shown.contains(&worktree.path.as_path()))
    }

    /// How many rows the Work section lists: every pull request the
    /// conversation worked on and every edited worktree none of them shows.
    /// The worktree it runs in, added only to keep its changes a click away,
    /// is not work it did.
    pub(crate) fn work_count(&self) -> usize {
        self.work_count
    }

    fn count_work(&self) -> usize {
        self.rows()
            .iter()
            .filter(|row| row.relation.worked_on())
            .count()
            + self.worktrees_alone().count()
    }

    /// Whether the Work section lists anything.
    pub(super) fn lists_work(&self) -> bool {
        self.rows().iter().any(|row| row.relation.worked_on()) || !self.worktrees().is_empty()
    }
}

/// When `work` last changed, for ordering the Work rows: its worktree's files
/// or commits, else, for a pull request with no worktree here, when GitHub
/// last updated it, as the Work board dates its cards. Work with neither,
/// such as the worktree the conversation runs in, sorts last.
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
        Work::Here(_) => None,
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
                    let delay = watch_retry_delay(
                        watched.as_ref().err(),
                        crate::daemon_health::retry_delay(),
                    );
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
                    std::thread::sleep(delay);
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

/// How long a reader of the daemon waits before connecting again after
/// `error`: a refusal the daemon will repeat waits longer than the daemon's
/// own `daemon_delay`, rather than asking again every few seconds.
pub(in crate::app) fn watch_retry_delay(
    error: Option<&crate::control::ControlError>,
    daemon_delay: Duration,
) -> Duration {
    match error {
        Some(crate::control::ControlError::Remote {
            retryable: false, ..
        }) => Duration::from_secs(30),
        _ => daemon_delay,
    }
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

/// One row of a Work or Mentioned list: a piece of work, or the row the
/// merged pull requests fold into.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Entry<'w> {
    Work(Work<'w>),
    /// `count` merged pull requests, listed after it while `open`.
    Merged {
        count: usize,
        open: bool,
    },
}

/// Whether `work` is a pull request that merged, as last read.
fn merged(work: &Work<'_>) -> bool {
    work.pull_request()
        .and_then(|row| row.pull_request.as_ref())
        .is_some_and(|pull_request| pull_request.state == crate::work::PullRequestState::Merged)
}

/// Whether `work` matches the search `query`, already lowercased: its
/// title, number, branch or folder name holds it. A query of digits, with
/// or without `#`, finds the pull request by number.
pub(crate) fn matches(work: &Work<'_>, query: &str) -> bool {
    let holds = |text: &str| text.to_lowercase().contains(query);
    if let Some(row) = work.pull_request() {
        // Digits find a number by its start; with a # they find only that.
        let (number, only) = match query.strip_prefix('#') {
            Some(number) => (number, true),
            None => (query, false),
        };
        if !number.is_empty() && number.chars().all(|c| c.is_ascii_digit()) {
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
        || holds(&work.scope_label())
}

/// Whether `work` is one of the merged pull requests a long list folds
/// away: any merged one but the work `shown`.
pub(crate) fn folds(work: &Work<'_>, shown: Option<&WorkKey>) -> bool {
    merged(work) && !shown.is_some_and(|key| work.is(key))
}

/// The rows a list of `work` draws. With a `query`, already lowercased,
/// only the work it matches, folded or not, so a search finds merged pull
/// requests too. Otherwise, when many have merged in a long list, they fold
/// into one row after the rest, listed beneath it while `merged_open`; the
/// work `shown` stays among the rest, so what the inspector shows is never
/// folded away.
pub(crate) fn entries<'w>(
    work: &[Work<'w>],
    shown: Option<&WorkKey>,
    query: Option<&str>,
    merged_open: bool,
) -> Vec<Entry<'w>> {
    if let Some(query) = query.filter(|query| !query.is_empty()) {
        return work
            .iter()
            .filter(|work| matches(work, query))
            .map(|work| Entry::Work(*work))
            .collect();
    }
    let folds = |work: &&Work<'_>| folds(work, shown);
    let count = work.iter().filter(folds).count();
    if count < FOLD_MERGED_AT || work.len() < FOLD_LIST_AT {
        return work.iter().map(|work| Entry::Work(*work)).collect();
    }
    let mut entries: Vec<Entry<'w>> = work
        .iter()
        .filter(|work| !folds(work))
        .map(|work| Entry::Work(*work))
        .collect();
    entries.push(Entry::Merged {
        count,
        open: merged_open,
    });
    if merged_open {
        entries.extend(work.iter().filter(folds).map(|work| Entry::Work(*work)));
    }
    entries
}

/// `card`'s list of `entries`, the Work section's or the Mentioned
/// section's, with the `shown` row expanded, and marked while `shown_open`
/// says its changes or files are open beneath, then the list's notes when
/// `with_note` asks for them. `openable` says whether Projects lists a
/// worktree, so it can be shown.
///
/// Returns the keyed rows, and where after them what the shown work's
/// changes go, when the list shows it.
///
/// Every row is a [`list_row`](crate::ui_controls::list_row) on the shared
/// list grid.
pub(super) fn view<'a>(
    card: CardId,
    state: &State,
    choices: &Choices,
    entries: &[Entry<'_>],
    shown: Option<&WorkKey>,
    shown_open: bool,
    with_note: bool,
    openable: &dyn Fn(&Path) -> bool,
    files: &dyn Fn(&ConversationPullRequest) -> Option<u64>,
    reviewable: &dyn Fn(&GitHubRepoKey, u64) -> bool,
    named_branch: &dyn Fn(&ConversationPullRequest) -> bool,
    candidate: &dyn Fn(&Path) -> Option<CandidateLink>,
) -> (Vec<([u8; 32], Element<'a, Action>)>, Option<usize>) {
    let mut children = Vec::with_capacity(entries.len() + 2);
    let mut after_shown = None;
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
        };
        let chosen = shown.is_some_and(|key| item.is(key));
        let details = chosen && state.details_open(choices, *item);
        let review = item
            .pull_request()
            .is_some_and(|row| reviewable(&row.repository, row.number));
        let named = item.pull_request().is_some_and(named_branch);
        children.push((
            row_key(*item, b"row\0"),
            work_row(
                card,
                list,
                state.held_at,
                *item,
                chosen && shown_open,
                details,
                openable,
                files,
                review,
                named,
                item.worktree().and_then(candidate),
            ),
        ));
        if details
            && let Some(details) = item
                .pull_request()
                .and_then(|row| chosen_details(row, state.held_at))
        {
            children.push((row_key(*item, b"details\0"), details));
        }
        if chosen {
            after_shown = Some(children.len());
        }
    }
    if with_note && let Some(note) = list.and_then(note) {
        children.push((*blake3::hash(b"note").as_bytes(), note));
    }
    (children, after_shown)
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

/// Why the list may be incomplete or out of date, when it may be.
fn note<'a>(list: &ConversationPullRequests) -> Option<Element<'a, Action>> {
    let line = |text: String| {
        design::caption(text)
            .line_height(iced::widget::text::LineHeight::Absolute(
                list::CAPTION_LINE.into(),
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

/// What the list says about how much of the conversation it was read from,
/// when not all of it.
fn coverage_note(coverage: &TranscriptCoverage) -> Option<String> {
    match coverage {
        TranscriptCoverage::Partial | TranscriptCoverage::Empty { partial: true } => {
            Some("Read from the latest part of this long conversation.".to_owned())
        }
        TranscriptCoverage::Unavailable { reason } => Some(reason.clone()),
        TranscriptCoverage::Complete
        | TranscriptCoverage::Empty { partial: false }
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
    /// What the subtitle says on hover: the pull request's details, or the
    /// worktree's uncommitted changes in full.
    faint_tip: Option<String>,
    /// What the label says on hover: the worktree's folder.
    label_tip: Option<String>,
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
    /// The row's accessible name, which says what the row draws and what it
    /// shows on hover. Checks have their own toggle button on the row, so
    /// every press of the row itself reviews the work.
    fn described(&self, _work: Work<'_>, marked: bool, _details: bool) -> String {
        let spoken = &self.spoken;
        let shown = if marked {
            format!("{spoken}, shown below")
        } else {
            format!("Show {spoken}")
        };
        std::iter::once(shown)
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
    // Choosing work in a worktree Projects doesn't list shows none of its
    // changes; its folder's tooltip says why.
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
            // The branch and folder are said on hover of the name, and the
            // pull request's size and staleness on hover of its subtitle; a
            // row without a subtitle says them all on its name. Tooltips open
            // below the row, so neither covers the other's text. The branch
            // need not be the pull request's: a rework of someone else's is
            // on a branch of its own.
            let folder = worktree.map(|worktree| match &worktree.branch {
                Some(branch) => format!("Branch {branch}\n{}", folder(&worktree.path)),
                None => folder(&worktree.path),
            });
            let lapsed = state.is_none() && last_state.is_some();
            let mut number_detail = pull_request_detail(list, row, lapsed);
            number_detail.splice(
                0..0,
                head_marks(row, worktree)
                    .into_iter()
                    .map(|mark| mark.label().to_owned()),
            );
            // Keep the capitalized hover-only lapsed notice out of
            // `number_detail`, which `RowParts::described` appends after
            // `spoken` (already carrying the lowercase lapsed sentence).
            let mut tip_detail = number_detail.clone();
            if lapsed {
                tip_detail.push(holds.lapsed_words(last_state));
            }
            let joined = |tip: Vec<String>| (!tip.is_empty()).then(|| tip.join("\n"));
            let has_subtitle = subtitle_number.is_some() || subtitle_diff.is_some();
            let (label_tip, faint_tip) = if has_subtitle {
                (folder, joined(tip_detail))
            } else {
                (joined(folder.into_iter().chain(tip_detail).collect()), None)
            };
            let files = files(row)
                .filter(|count| *count > 0)
                .map(|count| (count, files_said(count, false)));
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
                faint_tip,
                label_tip,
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
                faint_tip: uncommitted(worktree),
                label_tip: Some(folder(&worktree.path)),
                marks: Vec::new(),
                uncommitted: uncommitted(worktree),
                uncommitted_mark: false,
                unlisted: unlisted(&worktree.path),
            }
        }
        Work::Here(path) => {
            let name = work.scope_label();
            RowParts {
                glyph: crate::ui_controls::passive_icon(
                    crate::sidebar::worktree_icon(),
                    design::ROW_ICON_SIZE,
                ),
                spoken: format!("{name}, where this conversation runs"),
                name,
                subtitle_number: None,
                subtitle_diff: None,
                files: None,
                number_detail: Vec::new(),
                faint_tip: None,
                label_tip: Some(format!(
                    "{}\nWhere this conversation runs",
                    crate::ui_controls::display_path(path)
                )),
                marks: Vec::new(),
                uncommitted: None,
                uncommitted_mark: false,
                unlisted: None,
            }
        }
    }
}

fn work_row<'a>(
    card: CardId,
    list: Option<&ConversationPullRequests>,
    now: u64,
    work: Work<'_>,
    marked: bool,
    details: bool,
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
    let described = parts.described(work, marked, details);
    let RowParts {
        glyph,
        name,
        subtitle_number,
        subtitle_diff,
        files,
        faint_tip,
        label_tip,
        marks,
        uncommitted,
        uncommitted_mark,
        ..
    } = parts;
    // The tooltips sit on the name and the second line rather than the
    // whole row, so neither covers the other's text.
    let tipped = |element: Element<'a, Action>, tip: Option<String>| match tip {
        Some(tip) => crate::interaction::tooltip(element, tip),
        None => element,
    };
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
    let subtitle = subtitle(subtitle_diff, files, marks, subtitle_number)
        .map(|subtitle| tipped(subtitle, faint_tip));
    let mut row = crate::ui_controls::list_row(None, "")
        .label(label)
        .icon_element(glyph)
        .name(described)
        .selected(marked)
        .dense()
        .on_press(Action::Choose {
            card,
            key: work.key(),
        });
    if let Some(subtitle) = subtitle {
        row = row.caption_element(subtitle);
    }
    let opens = work.pull_request().and_then(|row| {
        let browser = Url::parse(&row.url()).ok()?;
        Some((row.number, review.then(|| open(row)).flatten(), browser))
    });
    let region = crate::ui_controls::hover_reveal::Region::new();
    let mut actions: Vec<Element<'a, Action>> = Vec::with_capacity(4);
    if let Some(pr) = work.pull_request().filter(|row| lists_checks(row, now)) {
        let (icon, label) = if marked && details {
            (Icon::ChevronUp, format!("Hide checks for #{}", pr.number))
        } else {
            (Icon::ChevronDown, format!("Show checks for #{}", pr.number))
        };
        actions.push(
            crate::ui_controls::icon_button(icon, label)
                .dense()
                .on_press(Action::ToggleChecks {
                    card,
                    key: work.key(),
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

/// A Work row's second line: the lines changed, the files glyph and count,
/// the status marks, then, pushed to the far end, the pull request's
/// number. `None` when there is nothing to put on it.
fn subtitle<'a>(
    diff: Option<String>,
    files: Option<(u64, String)>,
    marks: Vec<(Element<'a, Action>, String)>,
    number: Option<String>,
) -> Option<Element<'a, Action>> {
    if diff.is_none() && files.is_none() && marks.is_empty() && number.is_none() {
        return None;
    }
    let mut line: Vec<Element<'a, Action>> = Vec::with_capacity(marks.len() + 4);
    if let Some(diff) = diff {
        line.push(crate::ui_controls::change_counts(&diff));
    }
    if let Some((count, _)) = files {
        line.push(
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
    line.extend(marks.into_iter().map(|(mark, _)| mark));
    line.push(iced::widget::Space::new().width(Length::Fill).into());
    if let Some(number) = number {
        line.push(
            crate::ui_controls::FadeText::caption(number)
                .line_height(iced::widget::text::LineHeight::Absolute(
                    list::CAPTION_LINE.into(),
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
/// its worktree, opening and linking its pull request, then showing, copying
/// and opening its worktree. Only what the row has is offered: no worktree
/// entries for a pull request checked out nowhere here, and no branch to copy
/// from a detached head, or for a pull request whose branch neither its
/// worktree nor GitHub has named, which `named_branch` says. In a window
/// on `device`, the worktree is on that device, so its folder opens in the
/// device's files rather than in this computer's file manager.
fn menu_entries(
    card: CardId,
    work: Work<'_>,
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
        if review && let Some(opening) = open(row) {
            entries.push(item("Review pull request", Icon::PullRequest, opening));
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
                    copying: Copying::One(work.key()),
                    format: Some(format),
                },
            )
        }));
    }
    if let Some(path) = work.worktree() {
        let divided = !entries.is_empty();
        entries.push(MenuEntry {
            divided,
            ..item(
                "Show changes",
                Icon::Changes,
                Action::ShowChanges {
                    card,
                    key: work.key(),
                },
            )
        });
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
            label: device.map_or(Cow::Borrowed("Open folder"), |device| {
                Cow::Owned(format!("Browse files on {device}"))
            }),
            icon: Icon::OpenFolder,
            action: Action::OpenFolder(path.to_path_buf()),
            divided: false,
            within: None,
        });
    }
    entries
}

/// How many dense rows a chosen pull request adds beneath its row: its
/// checks, and a row for the rest when there are more. Opening it is the
/// row's own button, so a pull request with no checks to list adds none.
fn detail_rows(row: &ConversationPullRequest, now: u64) -> usize {
    if lists_checks(row, now) {
        row.checks.len().min(CHECKS_SHOWN) + usize::from(row.checks.len() > CHECKS_SHOWN)
    } else {
        0
    }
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

/// Whether a chosen pull request lists its checks: only an open one's
/// confirmed checks still matter.
fn lists_checks(row: &ConversationPullRequest, now: u64) -> bool {
    !row.checks.is_empty()
        && row
            .pull_request
            .as_ref()
            .is_some_and(|pull_request| pull_request.state == crate::work::PullRequestState::Open)
        && row_evidence_confirmed(row, now)
}

/// What a chosen pull request adds beneath its row: its checks, the ones
/// most in need of attention first, or nothing when it has none to list.
/// Its rows hang from the row's label column, so they read as belonging to
/// it.
fn chosen_details<'a>(row: &ConversationPullRequest, now: u64) -> Option<Element<'a, Action>> {
    if !lists_checks(row, now) {
        return None;
    }
    let mut rows: Vec<Element<'a, Action>> = Vec::with_capacity(detail_rows(row, now));
    {
        let mut checks: Vec<&Check> = row.checks.iter().collect();
        checks.sort_by_key(|check| check.state);
        for check in checks.iter().take(CHECKS_SHOWN) {
            rows.push(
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
                    .into(),
            );
        }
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
    }
    Some(
        widget::container(widget::column::with_children(rows).width(Length::Fill))
            .padding(Padding {
                left: list::ICON + list::GAP,
                ..Padding::ZERO
            })
            .width(Length::Fill)
            .into(),
    )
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

/// Opening the row's pull request, where Projects would open it.
fn open(row: &ConversationPullRequest) -> Option<Action> {
    Url::parse(&row.url()).ok().map(|url| Action::Open {
        repository: row.repository.clone(),
        number: row.number,
        url,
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
