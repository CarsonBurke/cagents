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

    fn is(&self, key: &WorkKey) -> bool {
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
    fn branch(self) -> Option<&'a str> {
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
    /// The daemon could not be asked for a list, and none has arrived. The
    /// watch keeps trying.
    lost: bool,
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

/// Where the inspected conversation's list is, for what its sections show
/// in place of rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Phase {
    /// Asked for, not yet arrived.
    Reading,
    /// Could not be asked for; asked again shortly.
    Unavailable,
    Listed,
    /// Nothing has run the conversation yet, so it has no work to list.
    Unstarted,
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
                self.lost = false;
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
                if self.conversation == Some(conversation) {
                    self.lost = self.list.is_none();
                }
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
        self.work_count = self.count_work();
        changed.then_some(self.conversation).flatten()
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

    /// Chooses `key` to show, unfolding its details. Choosing it again while
    /// it is `shown_open` folds or unfolds them instead.
    pub(super) fn choose(&self, choices: &mut Choices, key: WorkKey, shown_open: bool) {
        let Some(conversation) = self.conversation else {
            return;
        };
        match choices.0.get_mut(&conversation) {
            Some(chosen) if chosen.key == key && shown_open => chosen.details = !chosen.details,
            _ => {
                choices
                    .0
                    .insert(conversation, Chosen { key, details: true });
            }
        }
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

    /// A list whose transcript has not been read yet, and so names
    /// nothing, is still being read, not empty.
    pub(crate) fn phase(&self) -> Phase {
        match (&self.list, self.lost) {
            (Some(list), _) if unread(list) => Phase::Reading,
            (Some(_), _) => Phase::Listed,
            (None, true) => Phase::Unavailable,
            (None, false) => Phase::Reading,
        }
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

fn watch_retry_delay(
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
const ROW_SPACING: f32 = space::XXS;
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

/// `card`'s list of `work`, the Work section's or the Mentioned section's, with
/// the `shown` row expanded, and marked while `shown_open` says its changes
/// or files are open beneath, then the list's notes when `with_note` asks
/// for them. `openable` says whether Projects lists a worktree, so it can be
/// shown.
///
/// Every row is a [`list_row`](crate::ui_controls::list_row) on the shared
/// list grid, so [`height`] can say exactly how tall the list is.
pub(super) fn view<'a>(
    card: CardId,
    state: &State,
    choices: &Choices,
    work: &[Work<'_>],
    shown: Option<&WorkKey>,
    shown_open: bool,
    with_note: bool,
    openable: &dyn Fn(&Path) -> bool,
    reviewable: &dyn Fn(&GitHubRepoKey, u64) -> bool,
    candidate: &dyn Fn(&Path) -> Option<CandidateLink>,
) -> Element<'a, Action> {
    let mut children = Vec::with_capacity(work.len() + 2);
    let list = state.list.as_deref();
    for item in work {
        let chosen = shown.is_some_and(|key| item.is(key));
        let details = chosen && state.details_open(choices, *item);
        let review = item
            .pull_request()
            .is_some_and(|row| reviewable(&row.repository, row.number));
        children.push((
            row_key(*item, b"row\0"),
            work_row(
                card,
                list,
                *item,
                chosen && shown_open,
                details,
                openable,
                review,
                item.worktree().and_then(candidate),
            ),
        ));
        if details && let Some(details) = item.pull_request().and_then(chosen_details) {
            children.push((row_key(*item, b"details\0"), details));
        }
    }
    if with_note && let Some(note) = list.and_then(note) {
        children.push((*blake3::hash(b"note").as_bytes(), note));
    }
    crate::interaction::keyed_list_rows_with_spacing(children, ROW_SPACING)
}

/// How tall [`view`] draws the list, and how much of that the shown work's
/// expansion adds.
#[derive(Debug, Default, Clone, PartialEq)]
pub(crate) struct Height {
    /// The rows', with the spacing between them and the expansion.
    rows: f32,
    /// Whether the list has rows, which space the note from them.
    has_rows: bool,
    pub expanded: f32,
    /// The note's lines, which wrap to the width the list is drawn at.
    note: Vec<String>,
}

impl Height {
    /// How tall the list draws in a section `width` wide: its rows, and its
    /// note with each line wrapped as the panel wraps it.
    pub fn content(&self, width: f32) -> f32 {
        if self.note.is_empty() {
            return self.rows;
        }
        // The note's text runs between the list's gutters and its own inset.
        let text = width - 2.0 * (list::GUTTER + list::INSET);
        let lines: usize = self.note.iter().map(|line| wrapped_lines(line, text)).sum();
        let between = if self.has_rows { ROW_SPACING } else { 0.0 };
        self.rows + between + lines as f32 * list::CAPTION_LINE + 2.0 * NOTE_PADDING
    }
}

/// The height [`view`] gives the same arguments, from the row heights it
/// draws. Its note is measured at the width it is drawn,
/// [`Height::content`].
pub(super) fn height(
    state: &State,
    choices: &Choices,
    work: &[Work<'_>],
    shown: Option<Work<'_>>,
    with_note: bool,
) -> Height {
    let expanded = shown
        .filter(|shown| work.iter().any(|work| work.is(&shown.key())))
        .filter(|shown| state.details_open(choices, *shown))
        .and_then(|shown| shown.pull_request())
        .map(detail_rows)
        .filter(|rows| *rows > 0)
        .map_or(0.0, |rows| {
            ROW_SPACING + rows as f32 * design::DENSE_ROW_HEIGHT
        });
    let heights = work.iter().map(row_height);
    let between = work.len().saturating_sub(1) as f32 * ROW_SPACING;
    let note = if with_note {
        state.list.as_deref().map_or_else(Vec::new, note_lines)
    } else {
        Vec::new()
    };
    Height {
        rows: heights.sum::<f32>() + between + expanded,
        has_rows: !work.is_empty(),
        expanded,
        note,
    }
}

/// How many lines `line` takes, in the note's type, wrapped to `width`.
///
/// Shaped once per text, width and interface font, as a view asks on every
/// frame.
fn wrapped_lines(line: &str, width: f32) -> usize {
    use cosmic::iced::{
        Pixels, Size,
        advanced::text::{self, Paragraph as _},
    };
    thread_local! {
        static MEASURED: std::cell::RefCell<Vec<(String, u32, cosmic::iced::Font, usize)>> =
            const { std::cell::RefCell::new(Vec::new()) };
    }
    /// A few notes, in the few inspectors on screen, at their widths.
    const KEPT: usize = 8;
    let width = width.max(1.0);
    let key = width.to_bits();
    // The interface font follows the system's, which can change while the
    // window is open.
    let font = cosmic::font::default();
    if let Some(lines) = MEASURED.with_borrow(|measured| {
        measured
            .iter()
            .find(|(text, at, measured_in, _)| *at == key && *measured_in == font && text == line)
            .map(|(_, _, _, lines)| *lines)
    }) {
        return lines;
    }
    let paragraph = <cosmic::Renderer as text::Renderer>::Paragraph::with_text(text::Text {
        content: line,
        bounds: Size::new(width, f32::INFINITY),
        size: Pixels(design::TEXT_CAPTION),
        line_height: text::LineHeight::Absolute(Pixels(list::CAPTION_LINE)),
        font,
        align_x: text::Alignment::Left,
        align_y: cosmic::iced::alignment::Vertical::Top,
        shaping: text::Shaping::default(),
        wrapping: text::Wrapping::Word,
        ellipsize: text::Ellipsize::None,
    });
    let lines = ((paragraph.min_bounds().height / list::CAPTION_LINE).round() as usize).max(1);
    MEASURED.with_borrow_mut(|measured| {
        if measured.len() == KEPT {
            measured.remove(0);
        }
        measured.push((line.to_owned(), key, font, lines));
    });
    lines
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
            line(FORGE_ERROR_NOTE.to_owned()),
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

/// The lines [`note`] draws, each of which may wrap.
fn note_lines(list: &ConversationPullRequests) -> Vec<String> {
    list.forge_error
        .is_some()
        .then(|| FORGE_ERROR_NOTE.to_owned())
        .into_iter()
        .chain(coverage_note(&list.transcript))
        .collect()
}

/// The note's line while GitHub could not be read.
const FORGE_ERROR_NOTE: &str = "GitHub could not be read; states may be out of date.";

/// What the list says about how much of the conversation it was read from,
/// when not all of it.
fn coverage_note(coverage: &TranscriptCoverage) -> Option<String> {
    match coverage {
        TranscriptCoverage::Partial => {
            Some("Read from the latest part of this long conversation.".to_owned())
        }
        TranscriptCoverage::Unavailable { reason } => Some(reason.clone()),
        TranscriptCoverage::Complete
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

/// What a pull request's number says on hover: its size, and how old its
/// state is while GitHub cannot be reached to refresh it.
fn pull_request_detail(
    list: Option<&ConversationPullRequests>,
    row: &ConversationPullRequest,
) -> Vec<String> {
    let mut detail = Vec::with_capacity(2);
    if let Some(diff) = row.diff {
        let lines =
            crate::repository::line_change_counts(Some(diff.additions), Some(diff.deletions));
        if !lines.is_empty() {
            detail.push(format!("{lines} in the pull request"));
        }
    }
    if let Some(list) = list
        && list.forge_error.is_some()
        && let Some(at) = row.observed_at_unix_ms
        && list.generated_at_unix_ms.saturating_sub(at) > STALE_AFTER_MS
    {
        detail.push(format!(
            "State as of {}",
            crate::work_ui::age(list.generated_at_unix_ms, at, true)
        ));
    }
    detail
}

/// A merged or closed pull request's state, which its second line names.
fn finished_state(
    row: &ConversationPullRequest,
) -> Option<crate::sidebar::WorktreePullRequestState> {
    row.pull_request
        .as_ref()
        .filter(|pull_request| pull_request.state != crate::work::PullRequestState::Open)
        .map(crate::sidebar::WorktreePullRequestState::from_work)
}

/// An open pull request's checks and review as glyphs, as the board marks
/// them, each with what it says in words.
fn pull_request_marks<'a>(row: &ConversationPullRequest) -> Vec<(Element<'a, Action>, String)> {
    let mut marks = Vec::with_capacity(2);
    let Some(pull_request) = row
        .pull_request
        .as_ref()
        .filter(|pull_request| pull_request.state == crate::work::PullRequestState::Open)
    else {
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
/// A row names its work and marks what may need the user: an open pull
/// request's checks and review, and a worktree's uncommitted changes. It
/// does not say how the conversation came to list it. Counts, sizes and
/// folders are on hover.
struct RowParts<'a> {
    glyph: Element<'a, Action>,
    name: String,
    /// The name read out: a pull request's adds its state and number, which
    /// its glyph and second line draw.
    spoken: String,
    /// A pull request's number on the second line, after its repository
    /// when that is not the conversation's. A row without one is one line.
    number: Option<String>,
    /// What the row's name says of the pull request beyond its marks: its
    /// size, and how old its state is.
    number_detail: Vec<String>,
    /// What the number says on hover: the worktree's folder, then the
    /// details.
    number_tip: Option<String>,
    /// What the label says on hover: the worktree's folder.
    label_tip: Option<String>,
    /// Glyphs that give way to opening the pull request on hover.
    marks: Vec<(Element<'a, Action>, String)>,
    /// The worktree's uncommitted changes. Their mark stays while the
    /// pointer is on the row, so its tooltip can be read.
    uncommitted: Option<String>,
    /// Said when the worktree is not in Projects, which its folder's
    /// tooltip explains.
    unlisted: Option<&'static str>,
}

impl RowParts<'_> {
    /// The row's accessible name, which says what the row draws and what it
    /// shows on hover. Pressing a shown pull request again folds or unfolds
    /// its details, which nothing on the row draws, so it says which.
    fn described(&self, work: Work<'_>, marked: bool, details: bool) -> String {
        let spoken = &self.spoken;
        let shown = match work.pull_request() {
            Some(row) if marked && lists_checks(row) => {
                let verb = if details { "hide" } else { "list" };
                format!("{spoken}, shown below, press to {verb} its checks")
            }
            _ if marked => format!("{spoken}, shown below"),
            _ => format!("Show {spoken}"),
        };
        std::iter::once(shown)
            .chain(self.marks.iter().map(|(_, said)| said.clone()))
            .chain(self.uncommitted.clone())
            .chain(self.unlisted.map(str::to_owned))
            .chain(self.number_detail.iter().cloned())
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// How tall [`work_row`] draws `work`: two lines for a pull request whose
/// number goes beneath its title, one for anything else.
fn row_height(work: &Work<'_>) -> f32 {
    match work {
        Work::PullRequest { row, .. } if row.pull_request.is_some() => list::TWO_LINE_HEIGHT,
        _ => design::ROW_HEIGHT,
    }
}

fn row_parts<'a>(
    list: Option<&ConversationPullRequests>,
    work: Work<'_>,
    openable: &dyn Fn(&Path) -> bool,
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
            let state = row
                .pull_request
                .as_ref()
                .map(crate::sidebar::WorktreePullRequestState::from_work);
            let number = number_label(list, row);
            // Not yet known, a pull request is named by its number, which a
            // second line would only repeat. A finished one says so in words
            // after its number, not only by its glyph.
            let (name, second) = match &row.pull_request {
                Some(pull_request) => (
                    pull_request.title.clone(),
                    Some(match finished_state(row) {
                        Some(finished) => format!("{number} · {}", finished.label()),
                        None => number.clone(),
                    }),
                ),
                None => (number.clone(), None),
            };
            let spoken = match state {
                Some(state) => format!("{name}, {}, {number}", state.label().to_lowercase()),
                None => format!("{name}, state unknown"),
            };
            // The folder is said on hover of the number, beneath the title,
            // so the tooltip doesn't open over that number; a row without
            // one says it on its name.
            let folder = worktree.map(|worktree| folder(&worktree.path));
            let number_detail = pull_request_detail(list, row);
            let (label_tip, number_tip) = match second {
                Some(_) => {
                    let tip = folder
                        .into_iter()
                        .chain(number_detail.iter().cloned())
                        .collect::<Vec<_>>();
                    (None, (!tip.is_empty()).then(|| tip.join("\n")))
                }
                None => (folder, None),
            };
            RowParts {
                glyph: crate::ui_controls::pull_request_state_glyph(state, design::ROW_ICON_SIZE),
                name,
                spoken,
                number: second,
                number_detail,
                number_tip,
                label_tip,
                marks: pull_request_marks(row),
                uncommitted: worktree.and_then(uncommitted),
                unlisted: worktree.and_then(|worktree| unlisted(&worktree.path)),
            }
        }
        Work::Worktree(worktree) => {
            let name = worktree_branch(worktree);
            RowParts {
                glyph: crate::ui_controls::passive_icon(
                    crate::sidebar::worktree_icon(),
                    design::ROW_ICON_SIZE,
                ),
                spoken: name.clone(),
                name,
                number: None,
                number_detail: Vec::new(),
                number_tip: None,
                label_tip: Some(folder(&worktree.path)),
                marks: Vec::new(),
                uncommitted: uncommitted(worktree),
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
                number: None,
                number_detail: Vec::new(),
                number_tip: None,
                label_tip: Some(format!(
                    "{}\nWhere this conversation runs",
                    crate::ui_controls::display_path(path)
                )),
                marks: Vec::new(),
                uncommitted: None,
                unlisted: None,
            }
        }
    }
}

fn work_row<'a>(
    card: CardId,
    list: Option<&ConversationPullRequests>,
    work: Work<'_>,
    marked: bool,
    details: bool,
    openable: &dyn Fn(&Path) -> bool,
    review: bool,
    candidate: Option<CandidateLink>,
) -> Element<'a, Action> {
    let mut parts = row_parts(list, work, openable);
    // A candidate filed from the row's worktree is marked at rest and
    // opened from the row's hover actions or its menu.
    if let Some(candidate) = &candidate {
        parts.marks.push(candidate.mark());
    }
    let described = parts.described(work, marked, details);
    let RowParts {
        glyph,
        name,
        number,
        number_tip,
        label_tip,
        marks,
        uncommitted,
        ..
    } = parts;
    // The tooltips sit on the label and the number rather than the whole
    // row, so none of them covers another's, or the marks'.
    let label = crate::ui_controls::row_label(name);
    let mut row = crate::ui_controls::list_row(None, "")
        .label(match label_tip {
            Some(tip) => crate::interaction::tooltip(label, tip),
            None => label,
        })
        .icon_element(glyph)
        .name(described)
        .selected(marked)
        .on_press(Action::Choose {
            card,
            key: work.key(),
        });
    if let Some(number) = number {
        let line: Element<'a, Action> = crate::ui_controls::FadeText::caption(number)
            .line_height(iced::widget::text::LineHeight::Absolute(
                list::CAPTION_LINE.into(),
            ))
            .into();
        row = row.caption_element(match number_tip {
            Some(tip) => crate::interaction::tooltip(line, tip),
            None => line,
        });
    }
    let idle = (!marks.is_empty()).then(|| -> Element<'a, Action> {
        widget::row::with_children(marks.into_iter().map(|(mark, _)| mark).collect::<Vec<_>>())
            .spacing(space::XS)
            .align_y(Alignment::Center)
            .into()
    });
    // A pull request's actions show over the end of its row while the
    // pointer is on it or a button has focus, hiding its marks: reviewing it
    // here, where Projects can, and opening it on GitHub, which a merged or
    // closed one is mostly opened for. Pressing the rest of the row still
    // shows its changes here. At rest the title runs up to the marks, or to
    // the row's end without them, keeping no room for the hidden actions.
    if let Some(idle) = idle {
        row = row.marks(idle);
    }
    let opens = work.pull_request().and_then(|row| {
        let browser = Url::parse(&row.url()).ok()?;
        Some((row.number, review.then(|| open(row)).flatten(), browser))
    });
    let region = crate::ui_controls::hover_reveal::Region::new();
    let mut actions: Vec<Element<'a, Action>> = Vec::with_capacity(3);
    if let Some(candidate) = &candidate {
        actions.push(
            crate::ui_controls::icon_button(
                Icon::DraftPullRequest,
                format!("Open candidate {}", candidate.title),
            )
            .on_press(Action::OpenCandidate(candidate.id))
            .into(),
        );
    }
    if let Some((number, reviewing, browser)) = opens {
        if let Some(reviewing) = reviewing {
            actions.push(
                crate::ui_controls::icon_button(Icon::PullRequest, open_label(number, true))
                    .on_press(reviewing)
                    .into(),
            );
        }
        actions.push(
            crate::ui_controls::icon_button(Icon::PopOut, open_label(number, false))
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
            inspector_ground,
        );
    }
    // The changes mark comes last on every row, so it lines up down the
    // list, and stays while the pointer is on the row so its tooltip can be
    // read.
    if let Some(said) = uncommitted {
        row = row.trailing(crate::ui_controls::uncommitted_glyph(
            said,
            design::COMPACT_ICON_SIZE,
        ));
    }
    let row: Element<'a, Action> = row.into();
    let row = if revealing {
        crate::ui_controls::hover_reveal::region(row, &region)
    } else {
        row
    };
    let menu = menu_entries(card, work, review, candidate.map(|candidate| candidate.id));
    crate::interaction::context_menu_lazy(row, move || {
        let mut entries = Vec::with_capacity(menu.len() + 1);
        for entry in &menu {
            if entry.divided {
                entries.push(widget::menu::Item::Divider);
            }
            entries.push(widget::menu::Item::Button(
                entry.label.to_owned(),
                Some(entry.icon.handle()),
                MenuAction(&entry.action),
            ));
        }
        widget::menu::items(&HashMap::new(), entries)
    })
}

/// The surface the inspector's rows sit on: the panel's own background.
fn inspector_ground(theme: &cosmic::Theme) -> iced::Color {
    theme.cosmic().background(false).base.into()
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
    label: &'static str,
    icon: Icon,
    action: Action,
    /// Whether a rule sets it apart from the entries above it.
    divided: bool,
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
/// from a detached head.
fn menu_entries(
    card: CardId,
    work: Work<'_>,
    review: bool,
    candidate: Option<crate::candidates::CandidateId>,
) -> Vec<MenuEntry> {
    let item = |label, icon, action| MenuEntry {
        label,
        icon,
        action,
        divided: false,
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
                Action::OpenInBrowser(url.clone()),
            ));
            entries.push(item(
                "Copy link",
                Icon::Copy,
                Action::Copy {
                    text: url.into(),
                    notice: format!("Copied the link to #{}", row.number),
                },
            ));
        }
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
        if let Some(branch) = work.branch() {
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
        entries.push(item(
            "Open folder",
            Icon::OpenFolder,
            Action::OpenFolder(path.to_path_buf()),
        ));
    }
    entries
}

/// How many dense rows a chosen pull request adds beneath its row: its
/// checks, and a row for the rest when there are more. Opening it is the
/// row's own button, so a pull request with no checks to list adds none.
fn detail_rows(row: &ConversationPullRequest) -> usize {
    if lists_checks(row) {
        row.checks.len().min(CHECKS_SHOWN) + usize::from(row.checks.len() > CHECKS_SHOWN)
    } else {
        0
    }
}

/// Whether a chosen pull request lists its checks: only an open one's
/// still matter.
fn lists_checks(row: &ConversationPullRequest) -> bool {
    !row.checks.is_empty()
        && row
            .pull_request
            .as_ref()
            .is_some_and(|pull_request| pull_request.state == crate::work::PullRequestState::Open)
}

/// What a chosen pull request adds beneath its row: its checks, the ones
/// most in need of attention first, or nothing when it has none to list.
/// Its rows hang from the row's label column, so they read as belonging to
/// it.
fn chosen_details<'a>(row: &ConversationPullRequest) -> Option<Element<'a, Action>> {
    if !lists_checks(row) {
        return None;
    }
    let mut rows: Vec<Element<'a, Action>> = Vec::with_capacity(detail_rows(row));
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
mod tests {
    use super::*;
    use crate::work::{CheckState, PullRequest, PullRequestState, Relation};

    #[test]
    fn work_watch_retries_a_temporary_refusal_on_the_daemon_health_delay() {
        use crate::{control::ControlError, terminal::ipc::ProtocolErrorCode};

        let pending = ControlError::Remote {
            code: ProtocolErrorCode::TerminalUnavailable,
            message: "The conversation is not hosted yet".into(),
            retryable: true,
        };
        let unknown = ControlError::Remote {
            code: ProtocolErrorCode::InvalidRequest,
            message: "No such conversation".into(),
            retryable: false,
        };
        let daemon_delay = Duration::from_secs(2);
        assert_eq!(
            watch_retry_delay(Some(&pending), daemon_delay),
            daemon_delay
        );
        assert_eq!(
            watch_retry_delay(Some(&unknown), daemon_delay),
            Duration::from_secs(30)
        );
    }

    fn repo(owner: &str) -> GitHubRepoKey {
        GitHubRepoKey::new("github.com", None, owner, "repo").unwrap()
    }

    fn row(number: u64, relation: Relation) -> ConversationPullRequest {
        ConversationPullRequest {
            repository: repo("me"),
            number,
            relation,
            by_subagent: false,
            current_branch: false,
            pull_request: Some(PullRequest {
                number,
                title: format!("Change {number}"),
                url: format!("https://github.com/me/repo/pull/{number}"),
                state: PullRequestState::Open,
                draft: false,
                head_oid: String::new(),
                contains_local_head: false,
                checks: None,
                review: None,
                updated_at: String::new(),
                read: None,
            }),
            observed_at_unix_ms: None,
            diff: None,
            checks: Vec::new(),
        }
    }

    fn listed(
        conversation: TerminalId,
        revision: u64,
        rows: Vec<ConversationPullRequest>,
        first: bool,
    ) -> Watch {
        Watch::Listed {
            conversation,
            revision,
            list: Arc::new(ConversationPullRequests {
                generated_at_unix_ms: 0,
                repository: Some(repo("me")),
                pull_requests: rows,
                transcript: TranscriptCoverage::Complete,
                forge_error: None,
                worktrees: Vec::new(),
            }),
            first,
        }
    }

    fn check(name: &str, state: CheckState) -> Check {
        Check {
            name: name.to_owned(),
            workflow: String::new(),
            state,
            url: format!("https://github.com/me/repo/actions/{name}"),
        }
    }

    #[test]
    fn lists_follow_the_inspected_conversation_and_its_revisions() {
        let mut state = State::default();
        let conversation = TerminalId::new();
        assert!(state.retarget(Some(conversation)));
        // Retargeting to the conversation it already follows keeps it.
        assert!(!state.retarget(Some(conversation)));
        state.update(
            listed(conversation, 2, vec![row(1, Relation::Created)], true),
            &Observations::default(),
        );
        assert_eq!(state.rows().len(), 1);
        // An older revision on the same connection is not newer.
        state.update(
            listed(conversation, 1, Vec::new(), false),
            &Observations::default(),
        );
        assert_eq!(state.rows().len(), 1);
        // A reconnection starts its revisions again.
        state.update(
            listed(
                conversation,
                1,
                vec![row(1, Relation::Created), row(2, Relation::Mentioned)],
                true,
            ),
            &Observations::default(),
        );
        assert_eq!(state.work(None, &|_| true).len(), 1);
        assert!(state.mentioned(false).is_empty(), "unless the settings ask");
        assert_eq!(state.mentioned(true).len(), 1);
        assert!(state.lists_work());
        assert_eq!(state.phase(), Phase::Listed);
        // Another conversation's list is not this one's.
        state.update(
            listed(TerminalId::new(), 9, Vec::new(), true),
            &Observations::default(),
        );
        assert_eq!(state.rows().len(), 2);
        // The next conversation's list is read afresh.
        assert!(state.retarget(Some(TerminalId::new())));
        assert!(state.rows().is_empty());
        assert!(!state.lists_work());
        assert_eq!(state.phase(), Phase::Reading);
        assert!(state.retarget(None));
        assert!(state.conversation.is_none());
        assert!(!state.lists_work());
    }

    #[test]
    fn a_list_is_read_then_listed_and_a_lost_watch_says_so_only_until_one_arrives() {
        let conversation = TerminalId::new();
        let mut state = State::default();
        state.retarget(Some(conversation));
        assert_eq!(state.phase(), Phase::Reading);
        let lost = || Watch::Lost {
            conversation,
            error: "refused".to_owned(),
        };
        state.update(lost(), &Observations::default());
        assert_eq!(state.phase(), Phase::Unavailable);
        state.update(
            listed(conversation, 1, Vec::new(), true),
            &Observations::default(),
        );
        assert_eq!(state.phase(), Phase::Listed, "an empty list is listed");
        // A list that arrived stays what was true when the watch is lost.
        state.update(lost(), &Observations::default());
        assert_eq!(state.phase(), Phase::Listed);
        // Another conversation starts reading again.
        state.retarget(Some(TerminalId::new()));
        assert_eq!(state.phase(), Phase::Reading);
    }

    #[test]
    fn a_fresh_unread_list_keeps_the_work_already_listed() {
        let conversation = TerminalId::new();
        let mut state = State::default();
        state.retarget(Some(conversation));
        state.update(
            listed(conversation, 5, vec![row(4, Relation::Created)], true),
            &Observations::default(),
        );
        assert!(state.lists_work());
        // A restarted daemon lists the conversation afresh before reading
        // its transcript again.
        let Watch::Listed { list, .. } = listed(conversation, 1, Vec::new(), true) else {
            unreachable!()
        };
        let unread = Arc::new(ConversationPullRequests {
            transcript: TranscriptCoverage::Pending,
            ..(*list).clone()
        });
        state.update(
            Watch::Listed {
                conversation,
                revision: 1,
                list: unread,
                first: true,
            },
            &Observations::default(),
        );
        assert!(state.lists_work(), "the work it listed stays");
        assert_eq!(state.phase(), Phase::Listed);
        // The read that follows is what replaces it, even when it finds none.
        state.update(
            listed(conversation, 2, Vec::new(), false),
            &Observations::default(),
        );
        assert!(!state.lists_work());
        assert_eq!(state.phase(), Phase::Listed);
    }

    #[test]
    fn a_list_from_an_unread_transcript_is_still_reading() {
        let conversation = TerminalId::new();
        let mut state = State::default();
        state.retarget(Some(conversation));
        let pending = |revision, rows| {
            let Watch::Listed {
                conversation,
                revision,
                list,
                first,
            } = listed(conversation, revision, rows, revision == 1)
            else {
                unreachable!()
            };
            Watch::Listed {
                conversation,
                revision,
                list: Arc::new(ConversationPullRequests {
                    transcript: TranscriptCoverage::Pending,
                    ..(*list).clone()
                }),
                first,
            }
        };
        // The daemon lists a conversation before it has read its transcript:
        // that says nothing yet, so it is not "no work".
        state.update(pending(1, Vec::new()), &Observations::default());
        assert_eq!(state.phase(), Phase::Reading);
        // What a partly read transcript named is shown while the rest is read.
        state.update(
            pending(2, vec![row(4, Relation::Created)]),
            &Observations::default(),
        );
        assert_eq!(state.phase(), Phase::Listed);
        state.update(
            listed(conversation, 3, Vec::new(), false),
            &Observations::default(),
        );
        assert_eq!(
            state.phase(),
            Phase::Listed,
            "a read transcript with no work"
        );
    }

    fn worktree(path: &str, pull_request: Option<u64>) -> ConversationWorktree {
        ConversationWorktree {
            path: PathBuf::from(path),
            branch: Some(path.trim_start_matches('/').to_owned()),
            by_subagent: false,
            changed_paths: Some(1),
            diff: None,
            pull_request,
            last_activity_unix_ms: None,
        }
    }

    /// A list with `worktrees` beside its `rows`.
    fn with_worktrees(
        conversation: TerminalId,
        revision: u64,
        rows: Vec<ConversationPullRequest>,
        worktrees: Vec<ConversationWorktree>,
    ) -> Watch {
        let Watch::Listed {
            list, conversation, ..
        } = listed(conversation, revision, rows, revision == 1)
        else {
            unreachable!()
        };
        Watch::Listed {
            conversation,
            revision,
            list: Arc::new(ConversationPullRequests {
                worktrees,
                ..(*list).clone()
            }),
            first: revision == 1,
        }
    }

    /// `watch` arriving and its rows placed, with no worktree of its own.
    fn show(state: &mut State, watch: Watch) {
        state.update(watch, &Observations::default());
        state.place(None, &|_| true);
    }

    /// What each Work row is, top to bottom.
    fn rows_of(state: &State) -> Vec<String> {
        state
            .work(None, &|_| true)
            .iter()
            .map(|work| match work.pull_request() {
                Some(row) => format!("#{}", row.number),
                None => work.scope_label(),
            })
            .collect()
    }

    /// The rows go most recently changed first: a worktree by its files and
    /// commits, a pull request by its worktree's, or by GitHub's update when
    /// it has none here. While an agent edits two worktrees by turns, the
    /// rows hold still; a minute after they were sorted, the next list sorts
    /// them again.
    #[test]
    fn rows_go_most_recently_changed_first_and_hold_still_between_sorts() {
        const MINUTE: u64 = 60 * 1000;
        let at = |mut watch: Watch, now: u64| {
            let Watch::Listed { list, .. } = &mut watch else {
                unreachable!()
            };
            Arc::make_mut(list).generated_at_unix_ms = now;
            watch
        };
        let edited = |path: &str, pull_request, changed: u64| ConversationWorktree {
            last_activity_unix_ms: Some(changed),
            ..worktree(path, pull_request)
        };
        let mut merged = row(35, Relation::Updated);
        // 1970-01-01T00:00:05Z: GitHub's update, for a row with no worktree.
        merged.pull_request.as_mut().unwrap().updated_at = "1970-01-01T00:00:05Z".into();
        let rows = vec![row(41, Relation::Created), merged];
        let mut state = State::default();
        let conversation = TerminalId::new();
        state.retarget(Some(conversation));
        let list = |revision, cache: u64, docs: u64| {
            with_worktrees(
                conversation,
                revision,
                rows.clone(),
                vec![
                    edited("/cache", Some(41), cache),
                    edited("/docs", None, docs),
                ],
            )
        };
        // The daemon lists pull requests first; the rows go by time.
        show(&mut state, at(list(1, 1_000, 9_000), 10 * MINUTE));
        assert_eq!(rows_of(&state), ["docs", "#35", "#41"]);

        let mut choices = Choices::default();
        let shown_path = |state: &State, choices: &Choices| {
            let work = state.work(None, &|_| true);
            state
                .shown(choices, &work, &[], None, &|_| true)
                .and_then(Work::worktree)
                .map(Path::to_path_buf)
        };
        assert_eq!(shown_path(&state, &choices), Some(PathBuf::from("/cache")));
        state.choose(&mut choices, WorkKey::Worktree("/docs".into()), false);
        // #41's worktree is edited now, and docs' again: nothing moves
        // within the minute.
        show(
            &mut state,
            at(list(2, 10 * MINUTE + 1_000, 9_000), 10 * MINUTE + 1_000),
        );
        assert_eq!(rows_of(&state), ["docs", "#35", "#41"]);
        show(
            &mut state,
            at(
                list(3, 10 * MINUTE + 1_000, 10 * MINUTE + 2_000),
                10 * MINUTE + 2_000,
            ),
        );
        assert_eq!(rows_of(&state), ["docs", "#35", "#41"]);
        // A minute after the sort, the next list sorts them again.
        show(
            &mut state,
            at(list(4, 11 * MINUTE, 10 * MINUTE + 2_000), 11 * MINUTE),
        );
        assert_eq!(rows_of(&state), ["#41", "docs", "#35"]);
        assert_eq!(shown_path(&state, &choices), Some(PathBuf::from("/docs")));
        // And they hold again from there.
        show(
            &mut state,
            at(
                list(5, 11 * MINUTE, 11 * MINUTE + 1_000),
                11 * MINUTE + 1_000,
            ),
        );
        assert_eq!(rows_of(&state), ["#41", "docs", "#35"]);
    }

    /// While GitHub answers, a list fills in: its worktrees are found to head
    /// pull requests, and more pull requests arrive. No row the user can see
    /// moves to make room.
    #[test]
    fn rows_keep_their_places_while_the_list_fills_in() {
        let mut state = State::default();
        let conversation = TerminalId::new();
        state.retarget(Some(conversation));
        // What the transcript names before GitHub has answered.
        show(
            &mut state,
            with_worktrees(
                conversation,
                1,
                vec![row(41, Relation::Created)],
                vec![
                    worktree("/docs", None),
                    worktree("/retry", None),
                    worktree("/cache", None),
                ],
            ),
        );
        assert_eq!(rows_of(&state), ["#41", "docs", "retry", "cache"]);

        // `/retry` heads #38, `/cache` heads #41, and #35 is found. The
        // daemon lists pull requests first, which would move every row.
        show(
            &mut state,
            with_worktrees(
                conversation,
                2,
                vec![
                    row(41, Relation::Created),
                    row(38, Relation::Pushed),
                    row(35, Relation::Updated),
                ],
                vec![
                    worktree("/docs", None),
                    worktree("/retry", Some(38)),
                    worktree("/cache", Some(41)),
                ],
            ),
        );
        // `/retry` became #38 where it was; `/cache` is #41's, so its row
        // joined #41's, and #35 comes after what was shown.
        assert_eq!(rows_of(&state), ["#41", "docs", "#38", "#35"]);

        // A relation that changes the daemon's order moves nothing either.
        show(
            &mut state,
            with_worktrees(
                conversation,
                3,
                vec![
                    row(35, Relation::Created),
                    row(38, Relation::Pushed),
                    row(41, Relation::Updated),
                ],
                vec![
                    worktree("/docs", None),
                    worktree("/retry", Some(38)),
                    worktree("/cache", Some(41)),
                ],
            ),
        );
        assert_eq!(rows_of(&state), ["#41", "docs", "#38", "#35"]);

        // Work that leaves takes its row with it; what follows closes up.
        show(
            &mut state,
            with_worktrees(
                conversation,
                4,
                vec![row(41, Relation::Created), row(35, Relation::Updated)],
                vec![worktree("/docs", None), worktree("/cache", Some(41))],
            ),
        );
        assert_eq!(rows_of(&state), ["#41", "docs", "#35"]);

        // Another conversation starts from the daemon's order, even for a
        // worktree the last one showed in a later row.
        let other = TerminalId::new();
        state.retarget(Some(other));
        show(
            &mut state,
            with_worktrees(
                other,
                1,
                vec![row(7, Relation::Created)],
                vec![worktree("/docs", None)],
            ),
        );
        assert_eq!(rows_of(&state), ["#7", "docs"]);
    }

    /// A worktree that moves to another pull request's branch takes no row
    /// from a pull request still listed, so nothing between them moves.
    #[test]
    fn a_pull_request_keeps_its_row_when_its_worktree_moves_to_another() {
        let mut state = State::default();
        let conversation = TerminalId::new();
        state.retarget(Some(conversation));
        show(
            &mut state,
            with_worktrees(
                conversation,
                1,
                vec![row(1, Relation::Created)],
                vec![worktree("/a", Some(1)), worktree("/docs", None)],
            ),
        );
        show(
            &mut state,
            with_worktrees(
                conversation,
                2,
                vec![row(1, Relation::Created), row(2, Relation::Pushed)],
                vec![worktree("/a", Some(1)), worktree("/docs", None)],
            ),
        );
        assert_eq!(rows_of(&state), ["#1", "docs", "#2"]);
        // `/a` checks out #2's branch.
        show(
            &mut state,
            with_worktrees(
                conversation,
                3,
                vec![row(1, Relation::Created), row(2, Relation::Pushed)],
                vec![worktree("/a", Some(2)), worktree("/docs", None)],
            ),
        );
        assert_eq!(rows_of(&state), ["#1", "docs", "#2"]);
    }

    /// The conversation's own worktree, listed when none of its work is in
    /// a worktree Projects lists, keeps its row as work arrives after it,
    /// and when it is found to be work itself; while it isn't listed, it
    /// holds no row for later.
    #[test]
    fn the_conversations_own_worktree_keeps_its_row() {
        let here = Path::new("/main");
        let conversation = TerminalId::new();
        // Projects lists the conversation's own worktree, and `/a` when
        // `a_listed` says so.
        let fill = |state: &mut State, watch: Watch, a_listed: bool| -> Vec<String> {
            let openable = |path: &Path| path == here || (a_listed && path == Path::new("/a"));
            state.update(watch, &Observations::default());
            state.place(Some(here), &openable);
            state
                .work(Some(here), &openable)
                .iter()
                .map(|work| match work.pull_request() {
                    Some(row) => format!("#{}", row.number),
                    None => work.scope_label(),
                })
                .collect()
        };

        let mut state = State::default();
        state.retarget(Some(conversation));
        let list =
            |revision, rows, worktrees| with_worktrees(conversation, revision, rows, worktrees);
        assert_eq!(
            fill(
                &mut state,
                list(1, vec![row(1, Relation::Created)], Vec::new()),
                false
            ),
            ["#1", "main"]
        );
        let both = || vec![row(1, Relation::Created), row(2, Relation::Pushed)];
        assert_eq!(
            fill(&mut state, list(2, both(), Vec::new()), false),
            ["#1", "main", "#2"]
        );
        // The conversation edits its own worktree: the row is that work now.
        assert_eq!(
            fill(
                &mut state,
                list(3, both(), vec![worktree("/main", None)]),
                false
            ),
            ["#1", "main", "#2"]
        );

        // Hidden while #1 is checked out where Projects lists it, it
        // follows #2 once #1 is no longer checked out there.
        let mut state = State::default();
        state.retarget(Some(conversation));
        assert_eq!(
            fill(
                &mut state,
                list(
                    1,
                    vec![row(1, Relation::Created)],
                    vec![worktree("/a", Some(1))]
                ),
                true
            ),
            ["#1"]
        );
        assert_eq!(
            fill(
                &mut state,
                list(2, both(), vec![worktree("/a", Some(1))]),
                true
            ),
            ["#1", "#2"]
        );
        assert_eq!(
            fill(&mut state, list(3, both(), Vec::new()), true),
            ["#1", "#2", "main"]
        );
    }

    #[test]
    fn releasing_after_a_work_row_moves_does_not_choose_the_row_that_replaced_it() {
        use cosmic::iced::{
            Point, Rectangle, Size,
            advanced::{Layout, Shell, clipboard, layout, widget::Tree},
            mouse,
        };

        let state = State::default();
        let choices = Choices::default();
        let card = CardId::new();
        let docs = worktree("/docs", None);
        let cache = worktree("/cache", None);
        let render = |work: &[Work<'_>]| {
            view(
                card,
                &state,
                &choices,
                work,
                None,
                false,
                false,
                &|_| true,
                &|_, _| false,
                &|_| None,
            )
        };
        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let viewport = Rectangle::with_size(Size::new(260.0, 400.0));
        let cursor =
            mouse::Cursor::Available(Point::new(20.0, row_height(&Work::Worktree(&docs)) / 2.0));
        let update = |element: &mut Element<'_, Action>, tree: &mut Tree, event| {
            let layout = element.as_widget_mut().layout(
                tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, viewport.size()),
            );
            let mut messages = Vec::new();
            element.as_widget_mut().update(
                tree,
                &iced::Event::Mouse(event),
                Layout::new(&layout),
                cursor,
                &renderer,
                &mut clipboard::Null,
                &mut Shell::new(&mut messages),
                &viewport,
            );
            messages
        };

        let mut before = render(&[Work::Worktree(&docs), Work::Worktree(&cache)]);
        let mut tree = Tree::new(before.as_widget());
        let press = mouse::Event::ButtonPressed(mouse::Button::Left);
        let release = mouse::Event::ButtonReleased(mouse::Button::Left);
        assert!(update(&mut before, &mut tree, press).is_empty());

        let mut after = render(&[Work::Worktree(&cache), Work::Worktree(&docs)]);
        tree.diff(after.as_widget_mut());
        assert!(update(&mut after, &mut tree, release).is_empty());

        assert!(update(&mut after, &mut tree, press).is_empty());
        let messages = update(&mut after, &mut tree, release);
        assert!(matches!(
            messages.as_slice(),
            [Action::Choose { key: WorkKey::Worktree(path), .. }] if path == Path::new("/cache")
        ));
    }

    /// A pull request's title runs to its row's end at rest, keeping no
    /// room for the actions a hover shows over its end; a mark that is
    /// present ends it instead. Revealing the actions moves nothing, and a
    /// press on one is the action's, not the row's.
    #[test]
    fn a_pull_request_title_runs_under_its_hidden_actions() {
        use cosmic::iced::{
            Rectangle, Size,
            advanced::{
                Layout, Shell, clipboard, layout,
                widget::{Operation, Tree, operation},
            },
            mouse,
        };

        #[derive(Default)]
        struct Parts {
            texts: Vec<(String, Rectangle)>,
            focusables: Vec<Rectangle>,
        }
        impl Operation for Parts {
            fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
                operate(self);
            }
            fn text(&mut self, _: Option<&widget::Id>, bounds: Rectangle, text: &str) {
                self.texts.push((text.to_owned(), bounds));
            }
            fn focusable(
                &mut self,
                _: Option<&widget::Id>,
                bounds: Rectangle,
                _: &mut dyn operation::Focusable,
            ) {
                self.focusables.push(bounds);
            }
        }

        let width = 280.0;
        let viewport = Rectangle::with_size(Size::new(width, 400.0));
        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let card = CardId::new();
        let choices = Choices::default();
        let mut checked = row(2, Relation::Created);
        checked.checks = vec![check("lint", CheckState::Failed)];
        for (pull_request, marked) in [(row(1, Relation::Created), false), (checked, true)] {
            let title = pull_request
                .pull_request
                .as_ref()
                .map(|pr| pr.title.clone())
                .unwrap();
            let mut state = State::default();
            let conversation = TerminalId::new();
            state.retarget(Some(conversation));
            state.update(
                with_worktrees(conversation, 1, vec![pull_request], Vec::new()),
                &Observations::default(),
            );
            let work = state.work(None, &|_| true);
            let mut element = view(
                card,
                &state,
                &choices,
                &work,
                None,
                false,
                false,
                &|_| true,
                &|_, _| true,
                &|_| None,
            );
            let mut tree = Tree::new(&element);
            let node = element.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, viewport.size()),
            );
            let parts =
                |element: &mut Element<'_, Action>, tree: &mut Tree, node: &layout::Node| {
                    let mut parts = Parts::default();
                    element
                        .as_widget_mut()
                        .operate(tree, Layout::new(node), &renderer, &mut parts);
                    let title = parts
                        .texts
                        .iter()
                        .find(|(text, _)| *text == title)
                        .expect("the title is laid out")
                        .1;
                    (title, parts.focusables)
                };
            let (resting, focusables) = parts(&mut element, &mut tree, &node);
            let [row, .., browser] = focusables[..] else {
                panic!("the row and its actions: {focusables:?}");
            };
            let content_end = row.x + row.width - list::INSET;
            if marked {
                assert!(
                    resting.x + resting.width < content_end - design::COMPACT_ICON_SIZE as f32,
                    "{title:?} {resting:?} runs under its checks mark"
                );
            } else {
                assert!(
                    (resting.x + resting.width - content_end).abs() < 0.5,
                    "{title:?} {resting:?} stops short of the row's end at {content_end}"
                );
            }
            // The pointer over the shown browser action, over the end of the
            // title, opens the pull request rather than the row.
            let at = browser.center();
            let send =
                |element: &mut Element<'_, Action>, tree: &mut Tree, node: &layout::Node, event| {
                    let mut messages = Vec::new();
                    element.as_widget_mut().update(
                        tree,
                        &iced::Event::Mouse(event),
                        Layout::new(node),
                        mouse::Cursor::Available(at),
                        &renderer,
                        &mut clipboard::Null,
                        &mut Shell::new(&mut messages),
                        &viewport,
                    );
                    messages
                };
            send(
                &mut element,
                &mut tree,
                &node,
                mouse::Event::CursorMoved { position: at },
            );
            let mut messages = send(
                &mut element,
                &mut tree,
                &node,
                mouse::Event::ButtonPressed(mouse::Button::Left),
            );
            messages.extend(send(
                &mut element,
                &mut tree,
                &node,
                mouse::Event::ButtonReleased(mouse::Button::Left),
            ));
            assert!(
                matches!(messages.as_slice(), [Action::OpenInBrowser(_)]),
                "{title:?}: {messages:?}"
            );
        }
    }

    /// The height the list reports is the height it lays out at, so its
    /// section neither clips a row nor leaves a gap below the last.
    #[test]
    fn the_reported_height_is_the_laid_out_height() {
        use cosmic::iced::advanced::{layout, widget::Tree};

        let mut state = State::default();
        let conversation = TerminalId::new();
        state.retarget(Some(conversation));
        let mut created = row(1, Relation::Created);
        created.checks = (0..CHECKS_SHOWN + 2)
            .map(|index| check(&format!("check {index}"), CheckState::Passed))
            .chain([check("lint", CheckState::Failed)])
            .collect();
        // A lone worktree's row is one line, beside the pull requests' two.
        let mut unread = row(5, Relation::Pushed);
        unread.pull_request = None;
        state.update(
            with_worktrees(
                conversation,
                1,
                vec![
                    created,
                    row(2, Relation::Pushed),
                    unread,
                    row(3, Relation::Mentioned),
                    row(4, Relation::Mentioned),
                ],
                vec![worktree("/repo/notes", None)],
            ),
            &Observations::default(),
        );
        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let keys: Vec<WorkKey> = state.work(None, &|_| true).iter().map(Work::key).collect();
        // Shown work, whether it was chosen and so unfolds its checks, and
        // whether the list is the Mentioned section's rather than Work's.
        for (shown, chosen, mentions) in [
            (None, false, false),
            (Some(0), false, false),
            (Some(0), true, false),
            (Some(0), true, true),
            // A pull request with no checks unfolds nothing.
            (Some(1), true, false),
            (Some(1), true, true),
        ] {
            let key = shown.map(|index: usize| keys[index].clone());
            let mut choices = Choices::default();
            if chosen && let Some(key) = &key {
                state.choose(&mut choices, key.clone(), false);
            }
            let work = state.work(None, &|_| true);
            let mentioned = state.mentioned(true);
            let rows = if mentions { &mentioned } else { &work };
            let shown = key
                .as_ref()
                .and_then(|key| work.iter().copied().find(|work| work.is(key)));
            let mut element = view(
                CardId::new(),
                &state,
                &choices,
                rows,
                key.as_ref(),
                true,
                true,
                &|_| true,
                &|_, _| false,
                &|_| None,
            );
            let mut tree = Tree::new(&element);
            let node = element.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(
                    cosmic::iced::Size::ZERO,
                    cosmic::iced::Size::new(280.0, 2000.0),
                ),
            );
            // The section's width, with the list's gutters either side.
            let height =
                height(&state, &choices, rows, shown, true).content(280.0 + 2.0 * list::GUTTER);
            assert!(
                (node.size().height - height).abs() < 0.5,
                "{key:?} chosen {chosen} in mentions {mentions}: laid out {} but reported {height:?}",
                node.size().height,
            );
        }
    }

    /// The list's note wraps to the panel's width, and the height reported
    /// for it is the wrapped height, so its last line is never clipped.
    #[test]
    fn a_wrapped_note_reports_its_wrapped_height() {
        use cosmic::iced::advanced::{layout, widget::Tree};

        let mut state = State::default();
        let conversation = TerminalId::new();
        state.retarget(Some(conversation));
        let Watch::Listed { list, .. } =
            listed(conversation, 1, vec![row(1, Relation::Created)], true)
        else {
            unreachable!()
        };
        state.update(
            Watch::Listed {
                conversation,
                revision: 1,
                list: Arc::new(ConversationPullRequests {
                    transcript: TranscriptCoverage::Partial,
                    forge_error: Some("GitHub is unreachable".into()),
                    ..(*list).clone()
                }),
                first: true,
            },
            &Observations::default(),
        );
        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let choices = Choices::default();
        let work = state.work(None, &|_| true);
        let mut reported = Vec::new();
        // A list of work and the note beneath it, and a note alone, as the
        // Mentioned section shows it when there is no work.
        for (rows, width) in [
            (&work[..], 120.0),
            (&work[..], 280.0),
            (&work[..], 900.0),
            (&[][..], 120.0),
        ] {
            let mut element = view(
                CardId::new(),
                &state,
                &choices,
                rows,
                None,
                true,
                true,
                &|_| true,
                &|_, _| false,
                &|_| None,
            );
            let mut tree = Tree::new(&element);
            let node = element.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(
                    cosmic::iced::Size::ZERO,
                    cosmic::iced::Size::new(width, 2000.0),
                ),
            );
            let height =
                height(&state, &choices, rows, None, true).content(width + 2.0 * list::GUTTER);
            assert!(
                (node.size().height - height).abs() < 0.5,
                "{} rows {width} wide: laid out {} but reported {height}",
                rows.len(),
                node.size().height,
            );
            reported.push(height);
        }
        assert!(
            reported[0] >= reported[2] + 2.0 * list::CAPTION_LINE,
            "a narrow panel wraps both of the note's lines: {reported:?}"
        );
    }

    /// Returning to a conversation shows the work chosen in it, not the
    /// work chosen in the one visited in between.
    #[test]
    fn each_conversation_keeps_the_work_chosen_in_it() {
        let mut state = State::default();
        let mut choices = Choices::default();
        let (first, second) = (TerminalId::new(), TerminalId::new());
        let rows = || vec![row(1, Relation::Created), row(2, Relation::Pushed)];
        let show = |state: &mut State, conversation| {
            state.retarget(Some(conversation));
            state.update(
                listed(conversation, 1, rows(), true),
                &Observations::default(),
            );
        };
        let shown = |state: &State, choices: &Choices| {
            let work = state.work(None, &|_| true);
            state
                .shown(choices, &work, &[], None, &|_| true)
                .map(|work| work.key())
        };
        let number = |number| WorkKey::PullRequest {
            repository: repo("me"),
            number,
        };
        show(&mut state, first);
        assert_eq!(shown(&state, &choices), Some(number(1)));
        state.choose(&mut choices, number(2), false);
        show(&mut state, second);
        assert_eq!(
            shown(&state, &choices),
            Some(number(1)),
            "a new conversation starts at its default"
        );
        show(&mut state, first);
        assert_eq!(shown(&state, &choices), Some(number(2)));
    }

    /// Work shown because the conversation runs there stays folded; choosing
    /// it unfolds its checks, and choosing it again while its changes are
    /// open folds them.
    #[test]
    fn choosing_shown_work_again_folds_its_details() {
        let mut state = State::default();
        let mut choices = Choices::default();
        let conversation = TerminalId::new();
        state.retarget(Some(conversation));
        state.update(
            listed(conversation, 1, vec![row(1, Relation::Created)], true),
            &Observations::default(),
        );
        let key = WorkKey::PullRequest {
            repository: repo("me"),
            number: 1,
        };
        let open = |state: &State, choices: &Choices| {
            let work = state.work(None, &|_| true);
            state.details_open(choices, work[0])
        };
        assert!(!open(&state, &choices), "shown by default, folded");
        state.choose(&mut choices, key.clone(), true);
        assert!(open(&state, &choices));
        state.choose(&mut choices, key.clone(), true);
        assert!(!open(&state, &choices), "chosen again while shown folds");
        // Choosing it while its changes are closed is asking to see it all.
        state.choose(&mut choices, key.clone(), false);
        assert!(open(&state, &choices));
    }

    /// The conversation's own worktree stays listed while none of its work
    /// can be shown here, so its changes are never out of reach.
    #[test]
    fn where_the_chat_runs_is_listed_while_no_work_is_in_projects() {
        let mut state = State::default();
        let conversation = TerminalId::new();
        state.retarget(Some(conversation));
        let Watch::Listed { list, .. } = listed(conversation, 1, Vec::new(), true) else {
            unreachable!()
        };
        let mut list = Arc::unwrap_or_clone(list);
        list.worktrees = vec![worktree("/elsewhere", None)];
        state.update(
            Watch::Listed {
                conversation,
                revision: 1,
                list: Arc::new(list),
                first: true,
            },
            &Observations::default(),
        );
        let here = Path::new("/scratch");
        let listed = |openable: &dyn Fn(&Path) -> bool| {
            state
                .work(Some(here), openable)
                .iter()
                .map(Work::key)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            listed(&|path| path != Path::new("/elsewhere")),
            [
                WorkKey::Worktree(PathBuf::from("/elsewhere")),
                WorkKey::Worktree(PathBuf::from("/scratch")),
            ]
        );
        assert_eq!(
            listed(&|_| true),
            [WorkKey::Worktree(PathBuf::from("/elsewhere"))]
        );
    }

    #[test]
    fn work_lists_pull_requests_then_lone_worktrees_and_shows_where_the_chat_runs() {
        let mut state = State::default();
        let mut choices = Choices::default();
        let conversation = TerminalId::new();
        state.retarget(Some(conversation));
        let Watch::Listed { list, .. } = listed(
            conversation,
            1,
            vec![
                row(1, Relation::Created),
                row(2, Relation::Pushed),
                row(3, Relation::Mentioned),
            ],
            true,
        ) else {
            unreachable!()
        };
        let mut list = Arc::unwrap_or_clone(list);
        list.worktrees = vec![worktree("/feature", Some(2)), worktree("/scratch", None)];
        state.update(
            Watch::Listed {
                conversation,
                revision: 1,
                list: Arc::new(list),
                first: true,
            },
            &Observations::default(),
        );
        let here = Path::new("/scratch");
        let work = state.work(Some(here), &|_| true);
        // Mentions are not work, and #2's worktree is shown on its row.
        let keys: Vec<WorkKey> = work.iter().map(Work::key).collect();
        assert_eq!(
            keys,
            vec![
                WorkKey::PullRequest {
                    repository: repo("me"),
                    number: 1
                },
                WorkKey::PullRequest {
                    repository: repo("me"),
                    number: 2
                },
                WorkKey::Worktree(PathBuf::from("/scratch")),
            ]
        );
        assert_eq!(work[1].worktree(), Some(Path::new("/feature")));
        // Until one is chosen, the work where the chat runs is shown.
        assert_eq!(
            state
                .shown(&choices, &work, &[], Some(here), &|_| true)
                .map(|work| work.key()),
            Some(WorkKey::Worktree(PathBuf::from("/scratch")))
        );
        // Else the first checked out here, not a pull request with nothing
        // local to show.
        assert_eq!(
            state
                .shown(&choices, &work, &[], None, &|_| true)
                .map(|work| work.key()),
            Some(keys[1].clone())
        );
        // A worktree Projects does not list has nothing for the panel to
        // show, so the default passes over it.
        assert_eq!(
            state
                .shown(&choices, &work, &[], None, &|path| path
                    != Path::new("/feature"))
                .map(|work| work.key()),
            Some(keys[2].clone())
        );
        state.choose(&mut choices, keys[0].clone(), false);
        let work = state.work(Some(here), &|_| true);
        assert_eq!(
            state
                .shown(&choices, &work, &[], Some(here), &|_| true)
                .map(|work| work.key()),
            Some(keys[0].clone())
        );
        // A choice no longer listed gives way rather than showing nothing.
        state.choose(
            &mut choices,
            WorkKey::Worktree(PathBuf::from("/gone")),
            false,
        );
        let work = state.work(Some(here), &|_| true);
        assert_eq!(
            state
                .shown(&choices, &work, &[], Some(here), &|_| true)
                .map(|work| work.key()),
            Some(WorkKey::Worktree(PathBuf::from("/scratch")))
        );
    }

    #[test]
    fn where_the_chat_runs_is_listed_only_when_nothing_else_is_checked_out() {
        let mut state = State::default();
        let choices = Choices::default();
        let conversation = TerminalId::new();
        state.retarget(Some(conversation));
        state.update(
            listed(conversation, 1, vec![row(1, Relation::Created)], true),
            &Observations::default(),
        );
        let here = Path::new("/main");
        let work = state.work(Some(here), &|_| true);
        assert_eq!(work.len(), 2);
        assert!(matches!(work[1], Work::Here(path) if path == here));
        assert_eq!(work[1].scope_label(), "main");
        assert_eq!(
            state
                .shown(&choices, &work, &[], Some(here), &|_| true)
                .map(|work| work.key()),
            Some(WorkKey::Worktree(PathBuf::from("/main")))
        );
        // A conversation that worked on nothing has no Work at all.
        state.update(
            listed(conversation, 2, vec![row(1, Relation::Mentioned)], false),
            &Observations::default(),
        );
        assert!(state.work(Some(here), &|_| true).is_empty());
    }

    /// An open pull request's checks and review are glyphs that say in
    /// words what they mark; a closed one's no longer matter.
    #[test]
    fn an_open_pull_request_marks_its_checks_and_review() {
        let mut open = row(1, Relation::Created);
        open.checks = vec![
            check("lint", CheckState::Failed),
            check("test", CheckState::Passed),
            check("build", CheckState::Passed),
        ];
        open.pull_request.as_mut().unwrap().review = Some(crate::work::Review::ChangesRequested);
        let said: Vec<String> = pull_request_marks(&open)
            .into_iter()
            .map(|(_, said)| said)
            .collect();
        assert_eq!(said, ["Checks: 1 failing, 2 passed", "Changes requested"]);
        let mut merged = open.clone();
        merged.pull_request.as_mut().unwrap().state = PullRequestState::Merged;
        assert!(pull_request_marks(&merged).is_empty());
        open.checks.clear();
        open.pull_request.as_mut().unwrap().review = None;
        assert!(pull_request_marks(&open).is_empty());
    }

    /// A row's accessible name says what its glyphs and number draw, what
    /// its tooltips hold, and what pressing it will do. How the
    /// conversation came to list it is not said anywhere.
    #[test]
    fn a_rows_name_says_its_state_number_marks_and_changes() {
        let list = ConversationPullRequests {
            generated_at_unix_ms: 0,
            repository: Some(repo("me")),
            pull_requests: Vec::new(),
            transcript: TranscriptCoverage::Complete,
            forge_error: None,
            worktrees: Vec::new(),
        };
        let list = Some(&list);
        let mut draft = row(9, Relation::Edited);
        draft.pull_request.as_mut().unwrap().draft = true;
        draft.pull_request.as_mut().unwrap().review = Some(crate::work::Review::Required);
        draft.checks = vec![check("test", CheckState::Pending)];
        draft.diff = Some(crate::work::DiffStat {
            additions: 120,
            deletions: 30,
        });
        let mut checked_out = worktree("/repo/fix-cache", Some(9));
        checked_out.changed_paths = Some(2);
        checked_out.diff = Some(crate::work::DiffStat {
            additions: 8,
            deletions: 17,
        });
        let work = Work::PullRequest {
            row: &draft,
            worktree: Some(&checked_out),
        };
        let parts = row_parts(list, work, &|_| true);
        assert_eq!(parts.number.as_deref(), Some("#9"), "under the title");
        // The folder is on the number's hover, not the title's, whose
        // tooltip would open over the number.
        assert_eq!(parts.label_tip, None);
        assert_eq!(
            parts.number_tip.as_deref(),
            Some("/repo/fix-cache\n+120 −30 in the pull request")
        );
        assert_eq!(
            parts.described(work, false, false),
            "Show Change 9, draft, #9, Checks: 1 running, Review required, \
             2 uncommitted changes, +8 −17, +120 −30 in the pull request"
        );
        assert_eq!(
            parts.described(work, true, false),
            "Change 9, draft, #9, shown below, press to list its checks, \
             Checks: 1 running, Review required, 2 uncommitted changes, +8 −17, +120 −30 in the pull request"
        );
        assert_eq!(
            parts.described(work, true, true),
            "Change 9, draft, #9, shown below, press to hide its checks, \
             Checks: 1 running, Review required, 2 uncommitted changes, +8 −17, +120 −30 in the pull request"
        );

        // A merged one lists no checks, so pressing it unfolds nothing.
        let mut merged = row(3, Relation::Created);
        merged.pull_request.as_mut().unwrap().state = PullRequestState::Merged;
        merged.checks = vec![check("test", CheckState::Passed)];
        let work = Work::PullRequest {
            row: &merged,
            worktree: None,
        };
        assert_eq!(
            row_parts(list, work, &|_| true).described(work, true, true),
            "Change 3, merged, #3, shown below"
        );
        // A finished one says so in words after its number too, which its
        // name already read out; why it is listed is not said.
        merged.relation = Relation::Pushed;
        let work = Work::PullRequest {
            row: &merged,
            worktree: None,
        };
        assert_eq!(
            row_parts(list, work, &|_| true).number.as_deref(),
            Some("#3 · Merged")
        );
        merged.pull_request.as_mut().unwrap().state = PullRequestState::Closed;
        let work = Work::PullRequest {
            row: &merged,
            worktree: None,
        };
        let parts = row_parts(list, work, &|_| true);
        assert_eq!(parts.number.as_deref(), Some("#3 · Closed"));
        assert_eq!(
            parts.described(work, false, false),
            "Show Change 3, closed, #3"
        );

        // Another repository is named with its number, beneath the title.
        let mut upstream = row(4, Relation::Reviewed);
        upstream.repository = repo("upstream");
        let work = Work::PullRequest {
            row: &upstream,
            worktree: None,
        };
        let parts = row_parts(list, work, &|_| true);
        assert_eq!(parts.number.as_deref(), Some("upstream/repo#4"));
        assert_eq!(
            parts.described(work, false, false),
            "Show Change 4, open, upstream/repo#4"
        );
        // Not yet read, it is named by its number, with no second line.
        upstream.pull_request = None;
        let work = Work::PullRequest {
            row: &upstream,
            worktree: None,
        };
        let parts = row_parts(list, work, &|_| true);
        assert_eq!(parts.number, None);
        assert_eq!(
            parts.described(work, false, false),
            "Show upstream/repo#4, state unknown"
        );

        // A worktree Projects doesn't list draws no mark for it: its
        // folder's tooltip says why, and its name says so aloud.
        let edited = worktree("/repo/notes", None);
        let work = Work::Worktree(&edited);
        let parts = row_parts(list, work, &|_| false);
        assert_eq!(
            parts.described(work, true, false),
            "repo/notes, shown below, 1 uncommitted change, not in Projects"
        );
        let listed = row_parts(list, work, &|_| true);
        assert_eq!(
            listed.described(work, true, false),
            "repo/notes, shown below, 1 uncommitted change"
        );
        assert!(
            parts.label_tip.as_deref().is_some_and(
                |tip| tip.ends_with("Not in Projects, so its changes are not shown here")
            ),
            "{:?}",
            parts.label_tip
        );
        // A clean one has no mark at all.
        let mut clean = edited.clone();
        clean.changed_paths = Some(0);
        assert_eq!(uncommitted(&clean), None);
    }

    #[test]
    fn a_rows_number_and_link_name_its_pull_request() {
        let mut delegated = row(2, Relation::Created);
        delegated.by_subagent = true;
        let list = ConversationPullRequests {
            generated_at_unix_ms: 0,
            repository: Some(repo("me")),
            pull_requests: Vec::new(),
            transcript: TranscriptCoverage::Complete,
            forge_error: None,
            worktrees: Vec::new(),
        };
        assert_eq!(number_label(Some(&list), &delegated), "#2");
        delegated.repository = repo("upstream");
        delegated.pull_request = None;
        assert_eq!(number_label(Some(&list), &delegated), "upstream/repo#2");
        assert!(
            matches!(open(&delegated), Some(Action::Open { repository, number: 2, url })
            if repository == repo("upstream")
                && url.as_str() == "https://github.com/upstream/repo/pull/2")
        );
        delegated.repository = GitHubRepoKey::new("ghe.example", None, "me", "repo").unwrap();
        assert_eq!(
            number_label(Some(&list), &delegated),
            "ghe.example/me/repo#2"
        );
    }

    /// The button on a pull request's row says where it opens: the review
    /// pane when Projects would open it there, else the browser.
    #[test]
    fn a_rows_button_says_where_it_opens_the_pull_request() {
        assert_eq!(open_label(7, true), "Review #7");
        assert_eq!(open_label(7, false), "Open #7 in browser");
    }

    /// A row's menu opens and links its pull request, then shows, copies and
    /// opens its worktree; it offers only what the row has.
    #[test]
    fn a_rows_menu_offers_what_the_row_has() {
        let labels = |entries: &[MenuEntry]| -> Vec<&str> {
            entries
                .iter()
                .flat_map(|entry| {
                    entry
                        .divided
                        .then_some("—")
                        .into_iter()
                        .chain([entry.label])
                })
                .collect()
        };
        let card = CardId::new();
        let pull_request = row(9, Relation::Created);
        let mut checked_out = worktree("/repo/fix-cache", Some(9));
        checked_out.branch = Some("fix/cache".into());
        let work = Work::PullRequest {
            row: &pull_request,
            worktree: Some(&checked_out),
        };
        let entries = menu_entries(card, work, true, None);
        assert_eq!(
            labels(&entries),
            [
                "Review pull request",
                "Open in browser",
                "Copy link",
                "—",
                "Show changes",
                "Copy branch",
                "Copy path",
                "Open folder",
            ]
        );
        let action = |label: &str| {
            entries
                .iter()
                .find(|entry| entry.label == label)
                .map(|entry| entry.action.clone())
        };
        assert!(matches!(
            action("Review pull request"),
            Some(Action::Open { number: 9, .. })
        ));
        assert!(matches!(
            action("Copy link"),
            Some(Action::Copy { text, .. }) if text == "https://github.com/me/repo/pull/9"
        ));
        assert!(
            matches!(action("Copy branch"), Some(Action::Copy { text, .. }) if text == "fix/cache")
        );
        assert!(matches!(
            action("Copy path"),
            Some(Action::Copy { text, .. }) if text == "/repo/fix-cache"
        ));
        assert!(matches!(
            action("Open folder"),
            Some(Action::OpenFolder(path)) if path == Path::new("/repo/fix-cache")
        ));
        assert!(matches!(
            action("Show changes"),
            Some(Action::ShowChanges { card: shown, key }) if shown == card && key == work.key()
        ));

        // Not reviewable here, with no worktree: only its link.
        let elsewhere = Work::PullRequest {
            row: &pull_request,
            worktree: None,
        };
        assert_eq!(
            labels(&menu_entries(card, elsewhere, false, None)),
            ["Open in browser", "Copy link"]
        );
        // A worktree on a detached head has no branch to copy.
        let mut detached = worktree("/repo/notes", None);
        detached.branch = None;
        assert_eq!(
            labels(&menu_entries(card, Work::Worktree(&detached), false, None)),
            ["Show changes", "Copy path", "Open folder"]
        );
        // A candidate filed from the worktree is opened first.
        let candidate = uuid::Uuid::new_v4();
        let entries = menu_entries(card, Work::Worktree(&detached), false, Some(candidate));
        assert_eq!(
            labels(&entries),
            [
                "Open candidate",
                "—",
                "Show changes",
                "Copy path",
                "Open folder"
            ]
        );
        assert!(matches!(
            entries[0].action,
            Action::OpenCandidate(id) if id == candidate
        ));
    }
}
