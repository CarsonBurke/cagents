//! The daemon's Work board: one read model of every worktree and branch the
//! user is working on, shared by the CLI and the windows.
//!
//! A coordinator thread decides which projects to scan and a few workers
//! scan them, so one large checkout delays only itself. The watcher sees Git's
//! bookkeeping in every worktree, and the files of those someone works in, so
//! an idle daemon runs no Git: a scan follows a Git event and reads only what
//! it moved. A worktree whose files are not watched is polled only while
//! something may be changing it, and read once when a window starts watching
//! the board with its status long unread. A project whose bookkeeping cannot
//! be watched at all is polled. A separate forge thread polls
//! GitHub with bounded `gh` calls, so a slow forge delays no local scan.
//! Requests assemble a board from the latest facts without spawning a
//! process unless they ask for a fresh one. A publisher thread sends windows
//! that watch the board each changed board as soon as a scan, poll, pin or
//! session changes it.
mod board;
mod census;
mod conversations;
mod forge;
mod items;
mod removal;
mod scan;
mod store;
mod tickets;
mod transcript;

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, VecDeque},
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex, MutexGuard, Weak,
        atomic::{AtomicU64, Ordering},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

use super::{
    agent_execution,
    delivery::{DeliveryQueue, Outbound},
    file_revision::FileRevision,
    state::{ClientId, HostLock, SharedHost},
};
use crate::{
    agent::ActivityState,
    git_watch,
    model::{ProjectId, ProjectKind, WorktreeId},
    repository::CancellationToken,
    terminal_ipc::ServerMessage,
    work::{Board, Column, Forge, Item, Request, Response, Scope},
    workspace_model::ModelProject,
};

/// The shortest gap between two event-driven scans of one project; edits in
/// between coalesce into the next.
const SCAN_SPACING: Duration = Duration::from_secs(2);
/// A failed scan is retried this long after, or as soon as someone reads the
/// board; its changes wait for the retry.
const SCAN_RETRY: Duration = Duration::from_secs(30);
/// Polling a worktree whose files are not watched while something may be
/// changing it, and, in a project whose Git bookkeeping cannot be watched,
/// every other worktree and the worktree list.
const ACTIVE_POLL: Duration = Duration::from_secs(15);
const IDLE_POLL: Duration = Duration::from_secs(120);
/// A window that starts watching the board, as it comes into view or its
/// window regains focus, has every worktree whose files are not watched read
/// again once its status is this old, so the board a person looks at is
/// current without a rescan they ask for. A project whose bookkeeping cannot
/// be watched reads every worktree at this cadence all the time; this reads
/// only the unwatched ones, and only when someone looks.
const SHOWN_STALE: Duration = IDLE_POLL;
const SESSION_SAMPLE: Duration = Duration::from_secs(15);
/// While a window watches the board, sessions are sampled this often, so a
/// card's session state follows within it.
const WATCHED_SAMPLE: Duration = Duration::from_secs(5);
/// A session sampled within this long is still working; one late sample is
/// tolerated.
const LIVE_SESSION: Duration = Duration::from_secs(2 * SESSION_SAMPLE.as_secs());
/// A worktree edited within this long polls at the active cadence. Two idle
/// polls: an edit an idle poll found keeps the next one short too.
const LIVE_EDIT: Duration = Duration::from_secs(2 * IDLE_POLL.as_secs());
/// How often an agent's work in one worktree is written down.
const SESSION_STAMP: Duration = Duration::from_secs(60);
/// Checkpoint an open checkout's forge activity in case the daemon exits
/// before the scanner sees it close.
const FORGE_ACTIVITY_STAMP: Duration = Duration::from_secs(60 * 60);
const PROJECT_RETRY: Duration = Duration::from_secs(30);
const SETTINGS_REFRESH: Duration = Duration::from_secs(30);
/// A project counts as being read for this long after a request, or after a
/// watched conversation last needed its facts.
const READ_WINDOW: Duration = Duration::from_secs(120);
const FIRST_SCAN_WAIT: Duration = Duration::from_secs(5);
const FRESH_WAIT: Duration = Duration::from_secs(20);
/// A fresh request accepts a scan or poll this recent rather than another.
const FRESH_ENOUGH: Duration = Duration::from_secs(5);
/// Scan workers: one slow repository holds up only its own.
const SCAN_WORKERS: usize = 4;
/// Bursts of file events coalesce into one scanner pass per interval.
const TICK_FLOOR: Duration = Duration::from_millis(250);
/// Changes arriving together, such as several workers finishing at once, are
/// sent to watchers as one board.
const PUBLISH_FLOOR: Duration = Duration::from_millis(150);
/// A watched board whose open projects could not be read tries again after
/// this long.
const REPUBLISH_RETRY: Duration = Duration::from_secs(5);
/// The longest the publisher sleeps: unwatched, it waits for a watcher's
/// notification, and watched, for a change or the clock to move a card.
const UNWATCHED: Duration = Duration::from_secs(60 * 60);

#[derive(Default)]
struct SignalState {
    generation: u64,
    stopped: bool,
}

/// Wakes one worker thread; a notification before it waits is not lost.
#[derive(Default)]
struct Signal {
    state: Mutex<SignalState>,
    changed: Condvar,
}

impl Signal {
    fn notify(&self) {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        state.generation = state.generation.wrapping_add(1);
        self.changed.notify_all();
    }

    fn stop(&self) {
        self.state.lock().unwrap_or_else(|p| p.into_inner()).stopped = true;
        self.changed.notify_all();
    }

    fn observe(&self) -> Option<u64> {
        let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        (!state.stopped).then_some(state.generation)
    }

    fn wait(&self, observed: u64, timeout: Duration) {
        self.wait_for_change(observed, Some(timeout));
    }

    fn wait_for_change(&self, observed: u64, timeout: Option<Duration>) {
        let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let unchanged = |state: &mut SignalState| !state.stopped && state.generation == observed;
        if let Some(timeout) = timeout {
            let _ = self
                .changed
                .wait_timeout_while(state, timeout, unchanged)
                .unwrap_or_else(|p| p.into_inner());
        } else {
            drop(
                self.changed
                    .wait_while(state, unchanged)
                    .unwrap_or_else(|p| p.into_inner()),
            );
        }
    }
}

/// One project's scan, handed from the scanner to a worker.
struct Job {
    repository: PathBuf,
    id: ProjectId,
    previous: Option<Arc<scan::Local>>,
    change: git_watch::Change,
    full: bool,
    in_use: Arc<BTreeSet<PathBuf>>,
    hints: Arc<scan::ForgeHints>,
    sequence: u64,
}

#[derive(Default)]
struct JobsState {
    queue: VecDeque<Job>,
    stopped: bool,
}

/// Scans waiting for a worker.
#[derive(Default)]
struct Jobs {
    state: Mutex<JobsState>,
    ready: Condvar,
}

impl Jobs {
    fn push(&self, jobs: Vec<Job>) {
        if jobs.is_empty() {
            return;
        }
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .queue
            .extend(jobs);
        self.ready.notify_all();
    }

    fn stop(&self) {
        self.state.lock().unwrap_or_else(|p| p.into_inner()).stopped = true;
        self.ready.notify_all();
    }

    /// The next job, waiting for one; `None` once stopped.
    fn next(&self) -> Option<Job> {
        let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let mut state = self
            .ready
            .wait_while(state, |state| !state.stopped && state.queue.is_empty())
            .unwrap_or_else(|p| p.into_inner());
        if state.stopped {
            return None;
        }
        state.queue.pop_front()
    }
}

/// One open Git project as the board sees it.
struct Tracked {
    id: ProjectId,
    /// The registry assigns a new ordinal even when a project reopens at the same path.
    ordinal: u32,
    name: String,
    local: Option<Arc<scan::Local>>,
    scan_error: Option<String>,
    /// Scans handed to a worker, and the latest of them that completed. A
    /// fresh request waits for one that started after it asked.
    scans_started: u64,
    scans: u64,
    scanning: bool,
    /// What changed since the last scan; `Some` while a scan is wanted.
    pending: Option<git_watch::Change>,
    /// The pending scan re-reads every worktree's status, for a request
    /// that wants a fresh board.
    full: bool,
    /// A request asked for this scan and waits on it.
    urgent: bool,
    last_scan: Option<Instant>,
    /// When a scan that re-read every worktree last finished. Most scans
    /// read only what an event moved, so a recent one is not a fresh board.
    last_full_scan: Option<Instant>,
    /// Whether the watcher covers everything this project asked it to.
    covered: bool,
    /// With Git's bookkeeping watched, the worktrees whose own files are
    /// not: an edit there shows only at their next read. `None` while the
    /// bookkeeping is not known to be watched, so the project is polled.
    unwatched: Option<BTreeSet<WorktreeId>>,
    /// Uncovered only because native registration failed, so registering
    /// the same plan again may restore coverage.
    watch_recoverable: bool,
    hints: Arc<scan::ForgeHints>,
    forge: Forge,
    snapshot: Option<Arc<forge::Snapshot>>,
    forge_snapshot_dirty: bool,
    last_forge_activity_write: Option<Instant>,
    /// Polls begun, and the latest of them that completed.
    polls_started: u64,
    polls: u64,
    poll_requested: bool,
    /// A refresh asked for the next poll to read GitHub's listing, not
    /// only to ask whether it changed.
    fresh_requested: bool,
    last_poll: Option<Instant>,
    /// When a poll that read the listing whatever the probe said finished.
    last_fresh_poll: Option<Instant>,
    next_poll: Instant,
    failures: u32,
    /// The Unix second GitHub's rate limit admits this project's account
    /// again. Not a failure: no poll is due before it, and none waits past
    /// it. Wall-clock, as GitHub's reset is, so a suspend doesn't stretch it.
    paused_until: Option<u64>,
    memory: forge::Memory,
    /// When a CLI board or a watched conversation last read this project.
    /// Only the projects someone reads poll at the watched cadence.
    read_at: Option<Instant>,
    conversation_watched: bool,
}

/// Whether a poll that took a project's forge from `before` to `after` ended
/// an outage.
fn listing_recovered(before: &Forge, after: &Forge) -> bool {
    matches!(
        before,
        Forge::Unavailable { .. } | Forge::Synced { error: Some(_), .. }
    ) && matches!(after, Forge::Synced { error: None, .. })
}

impl Tracked {
    fn new(name: String, ordinal: u32, listings: forge::Listings) -> Self {
        Self {
            id: ProjectId::new(),
            ordinal,
            name,
            local: None,
            scan_error: None,
            scans_started: 0,
            scans: 0,
            scanning: false,
            pending: Some(full_change()),
            full: true,
            urgent: false,
            last_scan: None,
            last_full_scan: None,
            covered: false,
            unwatched: None,
            watch_recoverable: false,
            hints: Arc::default(),
            forge: Forge::Pending,
            snapshot: None,
            forge_snapshot_dirty: false,
            last_forge_activity_write: None,
            polls_started: 0,
            polls: 0,
            poll_requested: false,
            fresh_requested: false,
            last_poll: None,
            last_fresh_poll: None,
            next_poll: Instant::now(),
            failures: 0,
            paused_until: None,
            memory: forge::Memory::with_listings(listings),
            read_at: None,
            conversation_watched: false,
        }
    }

    /// Whether this project polls at the watched cadence: a window watches
    /// the whole board, or a request or conversation read it lately.
    fn being_read(&self, watching: bool) -> bool {
        watching
            || self.conversation_watched
            || self
                .read_at
                .is_some_and(|read_at| read_at.elapsed() < READ_WINDOW)
    }

    /// How long after a poll the next one is due.
    fn forge_interval(&self, watching: bool) -> Duration {
        if self.forge == Forge::NotGitHub {
            forge::NOT_GITHUB_INTERVAL
        } else {
            forge::interval(self.being_read(watching), self.failures)
        }
    }

    /// Keeps what the last poll read, says why this one could not, and backs
    /// off. A rate limit says when to ask again; doubling the wait as for an
    /// outage would leave the board stale for up to half an hour after it
    /// resets.
    fn poll_failed(&mut self, failure: forge::Failure) {
        match failure.retry_at.and_then(rate_limit_pause) {
            // GitHub answered, so earlier outages are over.
            Some(until) => {
                self.paused_until = Some(until);
                self.failures = 0;
            }
            None => self.failures = self.failures.saturating_add(1),
        }
        let error = failure.message;
        self.forge = match (&self.forge, &self.snapshot) {
            (Forge::Synced { at_unix_ms, .. }, Some(_)) => Forge::Synced {
                at_unix_ms: *at_unix_ms,
                error: Some(error),
            },
            _ => Forge::Unavailable { reason: error },
        };
    }

    /// Whether GitHub's rate limit still refuses this project's account.
    fn paused(&self) -> bool {
        self.paused_until.is_some_and(|until| !pause_over(until))
    }

    /// When the poll after one at `last` is due: when a rate limit resets,
    /// while one refuses the account.
    fn forge_deadline(&self, last: Instant, watching: bool) -> Instant {
        self.paused_until
            .map_or_else(|| last + self.forge_interval(watching), pause_ends)
    }

    /// Whether the forge poller should read this project now. A pause is
    /// over by the wall clock, which kept counting through a suspend that
    /// `next_poll` slept through.
    fn forge_due(&self, now: Instant) -> bool {
        self.poll_requested || self.next_poll <= now || self.paused_until.is_some_and(pause_over)
    }

    /// Records what a forge poll read, and when the next is due.
    fn polled(&mut self, outcome: forge::Outcome, synced_at: u64, watching: bool) {
        self.paused_until = None;
        match outcome {
            forge::Outcome::Synced(snapshot) => {
                self.failures = 0;
                let hints = snapshot.hints();
                self.forge = Forge::Synced {
                    at_unix_ms: synced_at,
                    error: None,
                };
                self.snapshot = Some(Arc::new(snapshot));
                // New branches or merges need measuring before the cards
                // they belong to are right.
                if *self.hints != hints {
                    self.hints = Arc::new(hints);
                    self.pending.get_or_insert_with(Default::default);
                }
            }
            forge::Outcome::NotGitHub => {
                self.failures = 0;
                self.forge = Forge::NotGitHub;
                self.snapshot = None;
            }
            forge::Outcome::Failed(failure) => self.poll_failed(failure),
        }
        self.next_poll = self.forge_deadline(Instant::now(), watching);
    }

    /// Records a read of this project. The first in a while brings its forge
    /// poll forward to the watched cadence, and refreshes a healthy listing
    /// that went stale while nobody read it, as a board request does. Returns
    /// whether the forge poller must reconsider its deadlines.
    fn read(&mut self, watching: bool) -> bool {
        let was_read = self.being_read(watching);
        self.read_at = Some(Instant::now());
        if was_read || self.forge == Forge::NotGitHub {
            return false;
        }
        let Some(last) = self.last_poll else {
            return false;
        };
        self.next_poll = self
            .next_poll
            .min(last + forge::interval(true, self.failures));
        if let Some(until) = self.paused_until {
            self.next_poll = self.next_poll.max(pause_ends(until));
        }
        if self.failures == 0 && !self.paused() && last.elapsed() >= forge::WATCHED_INTERVAL {
            self.poll_requested = true;
        }
        true
    }

    /// The shortest gap before this project's next scan.
    fn spacing(&self) -> Duration {
        if self.scan_error.is_some() {
            SCAN_RETRY
        } else {
            SCAN_SPACING
        }
    }

    fn restore_snapshot(&mut self, synced_at_unix_ms: u64, snapshot: forge::Snapshot) {
        self.hints = Arc::new(snapshot.hints());
        self.snapshot = Some(Arc::new(snapshot));
        self.last_forge_activity_write = Some(Instant::now());
        self.forge = Forge::Synced {
            at_unix_ms: synced_at_unix_ms,
            error: None,
        };
    }

    /// The pins a scan proves stale. A branch's pin follows it between
    /// worktrees, so it lasts while the branch is checked out, has a pull
    /// request in flight, or still exists without a finished one; a worktree
    /// card's lasts while the worktree exists.
    fn live_pin(&self, item: &str) -> bool {
        let Some(local) = &self.local else {
            return true;
        };
        match crate::work::ItemKey::from_storage_key(item) {
            Some(crate::work::ItemKey::Branch(branch)) => {
                if let Some((encoded, checkout)) = branch
                    .strip_prefix(':')
                    .and_then(|name| name.split_once(':'))
                {
                    let identity = format!(":{encoded}");
                    return local.worktrees.iter().any(|worktree| {
                        worktree.id.to_string() == checkout
                            && worktree.branch.as_deref() == Some(identity.as_str())
                    });
                }
                let pull_requests = self
                    .snapshot
                    .iter()
                    .flat_map(|snapshot| &snapshot.pull_requests)
                    .filter(|pull_request| pull_request.head_ref_name == branch);
                let (in_flight, finished) =
                    pull_requests.fold((false, false), |(in_flight, finished), pull_request| {
                        let live = forge::in_flight(pull_request);
                        (in_flight || live, finished || !live)
                    });
                in_flight
                    || local
                        .worktrees
                        .iter()
                        .any(|worktree| worktree.branch.as_ref() == Some(&branch))
                    || (local.branch_names.contains(&branch) && !finished)
            }
            Some(crate::work::ItemKey::Worktree(path)) => {
                local.worktrees.iter().any(|worktree| worktree.path == path)
            }
            None => true,
        }
    }
}

fn full_change() -> git_watch::Change {
    git_watch::Change {
        topology: true,
        ..git_watch::Change::default()
    }
}

struct Shared {
    projects: BTreeMap<PathBuf, Tracked>,
    /// GitHub facts shared by every local project that names the same remote.
    listings: forge::Listings,
    pins: BTreeMap<(PathBuf, String), Column>,
    session_activity: HashMap<PathBuf, u64>,
    /// Worktrees a live session runs in now, whose files are watched first.
    in_use: Arc<BTreeSet<PathBuf>>,
    /// Resolved Linear tickets by reference: a linked issue's id or a branch
    /// name's identifier.
    tickets: BTreeMap<String, store::Ticket>,
    /// Why Linear cannot be asked about tickets cards still want.
    linear_unavailable: Option<String>,
    stale_after_days: u16,
    /// When a CLI request last read the board. Tickets are resolved only
    /// while the board is read; a watched conversation reads its project's
    /// forge facts but shows no tickets.
    board_read_at: Option<Instant>,
    /// Whether a window watches the whole board.
    watching: bool,
}

impl Shared {
    fn track(
        &mut self,
        repository: &Path,
        name: &str,
        ordinal: u32,
        restored: Option<(u64, forge::Snapshot)>,
    ) -> &mut Tracked {
        use std::collections::btree_map::Entry;

        let create = || {
            let mut tracked = Tracked::new(name.to_owned(), ordinal, self.listings.clone());
            if let Some((at, snapshot)) = restored {
                tracked.restore_snapshot(at, snapshot);
            }
            tracked
        };
        let tracked = match self.projects.entry(repository.to_owned()) {
            Entry::Vacant(entry) => entry.insert(create()),
            Entry::Occupied(mut entry) if entry.get().ordinal != ordinal => {
                entry.insert(create());
                entry.into_mut()
            }
            Entry::Occupied(entry) => entry.into_mut(),
        };
        if tracked.name != name {
            tracked.name = name.to_owned();
        }
        tracked
    }

    /// A board request reads the projects in its scope, and the board's
    /// tickets. Only those projects poll faster.
    fn read_board(&mut self, selected: &[ModelProject]) {
        self.board_read_at = Some(Instant::now());
        for project in selected {
            if let Some(tracked) = self.projects.get_mut(&project.repository) {
                tracked.read(self.watching);
            }
        }
    }

    /// The tickets cards could show: every worktree's link, else its branch
    /// name's identifier, and the identifiers of the branches the user's open
    /// pull requests and closed drafts come from. A superset of the cards'
    /// tickets is fine; each is looked up once.
    fn wanted_tickets(&self) -> BTreeSet<tickets::Reference> {
        let mut wanted = BTreeSet::new();
        for tracked in self.projects.values() {
            for worktree in tracked
                .local
                .iter()
                .flat_map(|local| local.worktrees.iter())
            {
                let reference = match &worktree.link {
                    Some(link) => Some(tickets::Reference::linked(link)),
                    None => worktree
                        .branch
                        .as_deref()
                        .and_then(tickets::Reference::from_branch),
                };
                wanted.extend(reference);
            }
            for pull_request in tracked
                .snapshot
                .iter()
                .flat_map(|snapshot| snapshot.pull_requests.iter())
                .filter(|pull_request| forge::in_flight(pull_request))
            {
                wanted.extend(tickets::Reference::from_branch(&pull_request.head_ref_name));
            }
        }
        wanted
    }

    /// Whether anyone reads the board, which shows every project's tickets.
    fn board_being_read(&self) -> bool {
        self.watching
            || self
                .board_read_at
                .is_some_and(|read_at| read_at.elapsed() < READ_WINDOW)
    }

    /// A departing window stops the fast cadence immediately. Keep requested
    /// polls and failure backoff intact here, and reuse the last answer
    /// until its new interval expires rather than polling once more on
    /// detach. A window starting to watch, through `watch`, also brings
    /// failing polls forward, in `retry_failed_polls`.
    fn set_watching(&mut self, watching: bool) {
        if self.watching == watching {
            return;
        }
        self.watching = watching;
        for tracked in self.projects.values_mut() {
            if tracked.forge != Forge::NotGitHub
                && let Some(last) = tracked.last_poll
            {
                let deadline = tracked.forge_deadline(last, watching);
                tracked.next_poll = if tracked.failures > 0 {
                    tracked.next_poll.max(deadline)
                } else {
                    deadline
                };
            }
        }
    }

    /// When `tracked` next needs a re-read that no watcher event asked for.
    ///
    /// With Git's bookkeeping watched, only a worktree whose files are not
    /// is polled, and only while something may be changing it
    /// ([`worktree_live`](Self::worktree_live)): an idle project runs no Git.
    /// Otherwise each worktree polls on its own, one with recent work soon
    /// and the rest rarely, so a project with hundreds of checkouts and a few
    /// agents does not re-read every checkout at the agents' cadence, and its
    /// worktree list is read every [`IDLE_POLL`].
    fn next_poll(&self, tracked: &Tracked) -> Option<Instant> {
        let last = tracked.last_scan?;
        let worktrees = tracked.local.iter().flat_map(|local| &local.worktrees);
        match &tracked.unwatched {
            Some(unwatched) => worktrees
                .filter(|worktree| unwatched.contains(&worktree.id) && self.worktree_live(worktree))
                .map(|worktree| worktree.status_read_at.unwrap_or(last) + ACTIVE_POLL)
                .min(),
            None => std::iter::once(Self::list_due(tracked, last))
                .chain(worktrees.map(|worktree| self.worktree_due(worktree, last)))
                .min(),
        }
    }

    /// When a project whose bookkeeping is not watched reads its worktree
    /// list again.
    fn list_due(tracked: &Tracked, last_scan: Instant) -> Instant {
        tracked
            .local
            .as_ref()
            .and_then(|local| local.listed_at)
            .unwrap_or(last_scan)
            + IDLE_POLL
    }

    /// What a poll of `tracked` re-reads, if one is due. Reads that would
    /// come due before the next active poll join it, so they share one scan.
    fn due_polls(&self, tracked: &Tracked, now: Instant) -> Option<git_watch::Change> {
        if self.next_poll(tracked)? > now {
            return None;
        }
        let last = tracked.last_scan?;
        let soon = now + ACTIVE_POLL;
        let worktrees = tracked.local.iter().flat_map(|local| &local.worktrees);
        Some(match &tracked.unwatched {
            // Every live worktree is due within one active poll.
            Some(unwatched) => git_watch::Change {
                worktrees: worktrees
                    .filter(|worktree| {
                        unwatched.contains(&worktree.id) && self.worktree_live(worktree)
                    })
                    .map(|worktree| worktree.id)
                    .collect(),
                ..git_watch::Change::default()
            },
            // No event announces a commit or a fetch here, so each poll also
            // reads the refs: two processes, against one per worktree.
            None => git_watch::Change {
                worktrees: worktrees
                    .filter(|worktree| self.worktree_due(worktree, last) <= soon)
                    .map(|worktree| worktree.id)
                    .collect(),
                topology: Self::list_due(tracked, last) <= soon,
                references: true,
                ..git_watch::Change::default()
            },
        })
    }

    /// Brings each project's GitHub poll that is backing off after failures
    /// forward to one watched interval after the last attempt, as a window
    /// starts watching the board: someone coming back to look is the moment
    /// an outage that has ended should stop showing, and the interval keeps
    /// a window that comes and goes from asking a failing GitHub more often
    /// than a watched board polls a healthy one. A rate limit is not a
    /// failure here: it clears `failures` and waits for the reset GitHub
    /// named.
    fn retry_failed_polls(&mut self) {
        for tracked in self.projects.values_mut() {
            if tracked.failures == 0 || tracked.forge == Forge::NotGitHub {
                continue;
            }
            if let Some(last) = tracked.last_poll {
                tracked.next_poll = tracked.next_poll.min(last + forge::WATCHED_INTERVAL);
            }
        }
    }

    /// Asks for a read of each worktree whose files are not watched and
    /// whose status is [`SHOWN_STALE`], as a window starts watching the
    /// board: its cards come into view. Cards that stay in view are not
    /// read again on a timer; a project whose bookkeeping is not watched is
    /// polled anyway.
    fn read_stale(&mut self, now: Instant) -> bool {
        let mut asked = false;
        for tracked in self.projects.values_mut() {
            let (Some(unwatched), Some(local), Some(last)) =
                (&tracked.unwatched, &tracked.local, tracked.last_scan)
            else {
                continue;
            };
            let stale = local
                .worktrees
                .iter()
                .filter(|worktree| {
                    unwatched.contains(&worktree.id)
                        && now.saturating_duration_since(worktree.status_read_at.unwrap_or(last))
                            >= SHOWN_STALE
                })
                .map(|worktree| worktree.id)
                .collect::<BTreeSet<_>>();
            if !stale.is_empty() {
                tracked
                    .pending
                    .get_or_insert_with(Default::default)
                    .merge(git_watch::Change {
                        worktrees: stale,
                        ..git_watch::Change::default()
                    });
                asked = true;
            }
        }
        asked
    }

    /// Adds each due poll to its project's pending change. A project still
    /// scanning is left until its scan publishes: its facts predate that
    /// scan, which may already be reading the same worktrees.
    fn queue_polls(&mut self, now: Instant) {
        let polls = self
            .projects
            .iter()
            .filter(|(_, tracked)| !tracked.scanning)
            .filter_map(|(repository, tracked)| {
                Some((repository.clone(), self.due_polls(tracked, now)?))
            })
            .collect::<Vec<_>>();
        for (repository, change) in polls {
            let tracked = self.projects.get_mut(&repository).expect("listed above");
            tracked
                .pending
                .get_or_insert_with(Default::default)
                .merge(change);
        }
    }

    /// How long until some project needs the scanner: a pending scan once
    /// its spacing allows, otherwise its next poll. A scanning project's
    /// worker wakes the scanner when it is done.
    fn until_scan(&self, now: Instant) -> Option<Duration> {
        self.projects
            .values()
            .filter(|tracked| !tracked.scanning)
            .filter_map(|tracked| {
                if tracked.pending.is_some() {
                    let since = tracked
                        .last_scan
                        .map_or(Duration::MAX, |last| now.saturating_duration_since(last));
                    Some(tracked.spacing().saturating_sub(since))
                } else {
                    Some(self.next_poll(tracked)?.saturating_duration_since(now))
                }
            })
            .min()
    }

    fn worktree_due(&self, worktree: &scan::Worktree, last_scan: Instant) -> Instant {
        let interval = if self.worktree_live(worktree) {
            ACTIVE_POLL
        } else {
            IDLE_POLL
        };
        worktree.status_read_at.unwrap_or(last_scan) + interval
    }

    /// Whether something may be changing this checkout between scans: a
    /// working agent session sampled in it, or a file edited in the last few
    /// minutes (an agent launched elsewhere can edit a worktree by path, and
    /// each read refreshes this while it keeps editing). A card stays Active
    /// for the longer product window, but a finished edit must not keep an
    /// uncovered worktree running `git status` every 15 seconds for hours.
    /// A worktree with uncommitted changes or recent work has its files
    /// watched within the budget instead, so this polls only past it.
    fn worktree_live(&self, worktree: &scan::Worktree) -> bool {
        let within = |at: u64, window: Duration| {
            u128::from(now_unix_ms().saturating_sub(at)) <= window.as_millis()
        };
        self.session_activity
            .get(&worktree.path)
            .is_some_and(|&at| within(at, LIVE_SESSION))
            || worktree
                .dirty
                .as_ref()
                .and_then(|dirty| dirty.newest_modified_at_unix_ms)
                .is_some_and(|at| within(at, LIVE_EDIT))
    }
}

/// The connections watching the board and what they were last sent.
#[derive(Default)]
struct Publication {
    watchers: BTreeMap<ClientId, Weak<DeliveryQueue>>,
    revision: u64,
    /// The last board sent, with its generation time cleared. A successful
    /// pin write clears it so the next board confirms the write by revision.
    sent: Option<Board>,
}

impl Publication {
    /// Makes `board` the watchers' board, sending it to all but `except` when
    /// the contents changed or a pin write needs confirmation.
    fn offer(&mut self, host: &SharedHost, board: &Board, except: Option<ClientId>) {
        let mut comparable = board.clone();
        comparable.generated_at_unix_ms = 0;
        if self.sent.as_ref() == Some(&comparable) {
            return;
        }
        self.sent = Some(comparable);
        self.revision += 1;
        let proof = Arc::new(
            host.lock()
                .unwrap_or_else(|p| p.into_inner())
                .proof()
                .clone(),
        );
        let revision = self.revision;
        self.watchers.retain(|client, delivery| {
            if Some(*client) == except {
                return true;
            }
            let Some(delivery) = delivery.upgrade() else {
                return false;
            };
            delivery
                .push(Outbound::broadcast(
                    &proof,
                    ServerMessage::WorkBoard {
                        revision,
                        board: Box::new(board.clone()),
                    },
                ))
                .is_ok()
        });
    }
}

struct Inner {
    host: Weak<HostLock>,
    shared: Mutex<Shared>,
    /// Signalled whenever a scan or poll completes; requests wait on it.
    updated: Condvar,
    scanner: Signal,
    project_generation: AtomicU64,
    forge: Signal,
    /// Wakes the publisher when the board may have changed.
    publisher: Signal,
    /// Held while a board is assembled and sent, so watchers receive boards
    /// in the order their facts were read.
    publication: Mutex<Publication>,
    jobs: Jobs,
    /// `None` when the store could not be opened: the board still works, but
    /// pins and session history last only as long as the daemon.
    store: Mutex<Option<store::Store>>,
    /// The pull requests of conversations a window is watching.
    conversations: conversations::Conversations,
    cancellation: CancellationToken,
}

#[derive(Clone)]
pub(in crate::host) struct Handle(Arc<Inner>);

pub(in crate::host) struct Service {
    handle: Handle,
    threads: Vec<JoinHandle<()>>,
}

impl Service {
    pub(super) fn start(host: &SharedHost) -> Result<Self, String> {
        let path = crate::instance::project_dirs()
            .ok_or("the data directory is unavailable")?
            .data_dir()
            .join("work.sqlite3");
        Self::start_with(host, store::Store::open(&path))
    }

    fn start_with(host: &SharedHost, store: Result<store::Store, String>) -> Result<Self, String> {
        let store = store
            .inspect_err(|error| {
                tracing::warn!(%error, "Work board pins and session history will not persist");
            })
            .ok();
        let mut preference = StalePreference::default();
        let stale_after_days = preference.read(crate::instance::settings_path().as_deref());
        let handle = Handle::load(Arc::downgrade(host), store, stale_after_days);
        let mut service = Self {
            handle: handle.clone(),
            threads: Vec::new(),
        };
        let scanner = handle.clone();
        service.threads.push(
            std::thread::Builder::new()
                .name("work-scanner".into())
                .spawn(move || scanner.scan_loop(preference))
                .map_err(|error| error.to_string())?,
        );
        let forge = handle.clone();
        service.threads.push(
            std::thread::Builder::new()
                .name("work-forge".into())
                .spawn(move || forge.forge_loop())
                .map_err(|error| error.to_string())?,
        );
        let conversations = handle.clone();
        service.threads.push(
            std::thread::Builder::new()
                .name("work-conversations".into())
                .spawn(move || conversations.conversation_loop())
                .map_err(|error| error.to_string())?,
        );
        let publisher = handle.clone();
        service.threads.push(
            std::thread::Builder::new()
                .name("work-publisher".into())
                .spawn(move || publisher.publish_loop())
                .map_err(|error| error.to_string())?,
        );
        for _ in 0..SCAN_WORKERS {
            let worker = handle.clone();
            service.threads.push(
                std::thread::Builder::new()
                    .name("work-scan".into())
                    .spawn(move || worker.scan_worker())
                    .map_err(|error| error.to_string())?,
            );
        }
        Ok(service)
    }

    pub(super) fn handle(&self) -> Handle {
        self.handle.clone()
    }
}

#[cfg(test)]
impl Handle {
    /// A service on `host` whose threads are not running, so a test
    /// drives each pass itself.
    pub(super) fn idle(host: Weak<crate::host::state::HostLock>) -> Self {
        Self::load(host, None, 7)
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        self.handle.0.cancellation.cancel();
        self.handle.0.scanner.stop();
        self.handle.0.forge.stop();
        self.handle.0.publisher.stop();
        self.handle.0.conversations.signal.stop();
        self.handle.0.jobs.stop();
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}

#[derive(Default)]
struct StalePreference {
    cached: Option<(FileRevision, u16)>,
}

impl StalePreference {
    fn read(&mut self, path: Option<&Path>) -> u16 {
        let Some(path) = path else {
            return crate::work::DEFAULT_STALE_AFTER_DAYS;
        };
        let revision = match std::fs::metadata(path) {
            Ok(metadata) => FileRevision::of(&metadata),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                self.cached = None;
                return crate::work::DEFAULT_STALE_AFTER_DAYS;
            }
            Err(_) => None,
        };
        if let Some((cached, days)) = self.cached
            && Some(cached) == revision
        {
            return days;
        }
        self.cached = None;
        match crate::work::stale_after_days(path) {
            Ok(days) => {
                // The settings writer replaces the file, so qualify the read
                // with the version both before and after it.
                if let Some(revision) = revision
                    && cagents::fs_watch::filesystem::supports_file_revisions(path)
                    && std::fs::metadata(path)
                        .ok()
                        .as_ref()
                        .and_then(FileRevision::of)
                        == Some(revision)
                {
                    self.cached = Some((revision, days));
                }
                days
            }
            Err(error) => {
                tracing::warn!(%error, "the Work board's stale window falls back to its default");
                crate::work::DEFAULT_STALE_AFTER_DAYS
            }
        }
    }
}

fn now_unix_ms() -> u64 {
    crate::chat::now_ms().unwrap_or_default()
}

/// The longest a rate limit may pause a project's polls. GitHub's primary
/// window is an hour; a later reset, as from a skewed clock, is asked about
/// again by then rather than trusted.
const RATE_LIMIT_PAUSE_MAX: Duration = Duration::from_secs(61 * 60);

/// The nearest reset, in seconds, that pauses polls rather than counting as
/// a failure. GitHub refusing a request the shared budget had admitted
/// again, with a reset about now, means this clock runs ahead of GitHub's:
/// waiting for that reset would ask again every poll until GitHub's.
const RATE_LIMIT_PAUSE_MIN: u64 = 2;

/// How often the forge poller looks at the wall clock while a rate limit
/// pauses a project.
const PAUSED_WAKE: Duration = Duration::from_secs(60);

/// The Unix second until which a rate limit resetting at `retry_at` pauses
/// polls: the second after it, as the shared budget counts. `None` when it
/// resets too soon to trust, which backs off as an outage does.
fn rate_limit_pause(retry_at: u64) -> Option<u64> {
    let now = crate::github::polling::now();
    (retry_at > now + RATE_LIMIT_PAUSE_MIN)
        .then(|| (retry_at + 1).min(now + RATE_LIMIT_PAUSE_MAX.as_secs()))
}

/// Whether a pause until Unix second `until` is over.
fn pause_over(until: u64) -> bool {
    until <= crate::github::polling::now()
}

/// The instant a pause until Unix second `until` ends, by this process's
/// monotonic clock.
fn pause_ends(until: u64) -> Instant {
    Instant::now() + Duration::from_secs(until.saturating_sub(crate::github::polling::now()))
}

fn open_projects(host: &SharedHost) -> Result<Vec<ModelProject>, String> {
    agent_execution::registry(host)?
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .projects()
}

/// Live sessions with their directories canonicalized, so a session started
/// through a symlink still lands on its worktree. The sessions of
/// automations that answer permission prompts are left out: they decide for
/// the person, and are not their work.
fn live_sessions(host: &SharedHost) -> Vec<board::LiveSession> {
    let reviewers: Vec<crate::model::TerminalId> = agent_execution::registry(host)
        .and_then(|registry| {
            let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
            let mut sessions = Vec::new();
            for id in registry.prompt_answering_automations()? {
                sessions.extend(
                    registry
                        .agents(Some(&crate::agent_execution::Origin::Automation { id }))?
                        .iter()
                        .filter_map(|agent| agent.session.as_ref().map(|session| session.id())),
                );
            }
            Ok(sessions)
        })
        .unwrap_or_default();
    agent_execution::live_sessions(host)
        .into_iter()
        .filter(|live| !reviewers.contains(&live.id))
        .map(|live| board::LiveSession {
            id: live.id,
            provider: live.provider,
            title: live.title.or(live.terminal_title),
            state: live.state,
            directory: std::fs::canonicalize(&live.directory).unwrap_or(live.directory),
        })
        .collect()
}

impl Handle {
    /// A committed workspace edit changed the project rows the scanner uses.
    pub(super) fn projects_changed(&self) {
        self.0.project_generation.fetch_add(1, Ordering::Release);
        self.0.scanner.notify();
    }

    /// Associations from the last successful local and forge reads. Candidate
    /// paging does not start or wait for a Work scan.
    pub(super) fn candidate_pull_request_worktrees(
        &self,
        project: Option<&Path>,
    ) -> Vec<(PathBuf, PathBuf, String)> {
        let projects: Vec<_> = self
            .shared()
            .projects
            .iter()
            .filter(|(repository, _)| project.is_none_or(|key| *repository == key))
            .filter_map(|(repository, tracked)| {
                Some((
                    repository.clone(),
                    tracked.local.clone()?,
                    tracked.snapshot.clone()?,
                ))
            })
            .collect();
        let mut associations = Vec::new();
        for (repository, local, snapshot) in projects {
            if repository.to_str().is_none() {
                continue;
            }
            for worktree in &local.worktrees {
                if let Some(branch) = &worktree.branch
                    && let Some(name) = crate::work::branch_name(branch).to_str()
                    && worktree.path.to_str().is_some()
                    && snapshot.for_branch(name, None).is_some()
                {
                    associations.push((repository.clone(), worktree.path.clone(), branch.clone()));
                }
            }
        }
        associations.sort_unstable();
        associations
    }

    fn project_generation(&self) -> u64 {
        self.0.project_generation.load(Ordering::Acquire)
    }

    fn load(host: Weak<HostLock>, mut store: Option<store::Store>, stale_after_days: u16) -> Self {
        let mut shared = Shared {
            projects: BTreeMap::new(),
            listings: forge::Listings::default(),
            pins: BTreeMap::new(),
            session_activity: HashMap::new(),
            in_use: Arc::default(),
            tickets: BTreeMap::new(),
            linear_unavailable: None,
            stale_after_days,
            board_read_at: None,
            watching: false,
        };
        if let Some(store) = &mut store {
            let restored = (|| -> Result<(), String> {
                shared.pins = store.pins()?;
                shared.session_activity = store.session_activity()?;
                shared.tickets = store.tickets()?;
                Ok(())
            })();
            if let Err(error) = restored {
                tracing::warn!(%error, "the Work board store could not be read");
            }
        }
        Self(Arc::new(Inner {
            host,
            shared: Mutex::new(shared),
            updated: Condvar::new(),
            scanner: Signal::default(),
            project_generation: AtomicU64::new(1),
            forge: Signal::default(),
            publisher: Signal::default(),
            publication: Mutex::new(Publication::default()),
            jobs: Jobs::default(),
            store: Mutex::new(store),
            conversations: conversations::Conversations::default(),
            cancellation: CancellationToken::new(),
        }))
    }

    fn shared(&self) -> MutexGuard<'_, Shared> {
        self.0.shared.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn store<T>(
        &self,
        operation: impl FnOnce(&mut store::Store) -> Result<T, String>,
    ) -> Option<T> {
        let mut store = self.0.store.lock().unwrap_or_else(|p| p.into_inner());
        let result = operation(store.as_mut()?);
        result
            .inspect_err(|error| tracing::warn!(%error, "the Work board store operation failed"))
            .ok()
    }

    fn restore_snapshots<'a>(
        &self,
        missing: &[&'a Path],
    ) -> BTreeMap<&'a Path, (u64, forge::Snapshot)> {
        let rows = self
            .store(|store| {
                Ok(missing
                    .iter()
                    .filter_map(|&repository| match store.forge_snapshot(repository) {
                        Ok(row) => row.map(|row| (repository, row)),
                        Err(error) => {
                            tracing::warn!(%error, "the Work board forge snapshot could not be read");
                            None
                        }
                    })
                    .collect::<Vec<_>>())
            })
            .unwrap_or_default();
        rows.into_iter()
            .filter_map(|(repository, (at, snapshot))| {
                // A listing written in an older format is polled again.
                let snapshot = serde_json::from_str(&snapshot).ok()?;
                Some((repository, (at, snapshot)))
            })
            .collect()
    }

    pub(super) fn process(&self, host: &SharedHost, request: Request) -> Result<Response, String> {
        match request {
            Request::Board { scope, fresh } => self.board(host, &scope, fresh).map(Response::Board),
            Request::Pin {
                scope,
                item,
                column,
            } => self
                .pin(host, &scope, &item, column)
                .map(|item| Response::Pinned(Box::new(item))),
            Request::PinCard {
                repository,
                key,
                column,
            } => {
                let board = self.board(host, &Scope::Project(repository.clone()), false)?;
                let item = Self::exact_card(&board, &repository, &key)?;
                self.save_pin(item, column, board.stale_after_days)
                    .map(|(_, through_revision)| Response::PinSaved { through_revision })
            }
            Request::RemovalPlan { scope, item, fetch } => self
                .removal_plan(host, &scope, &item, fetch)
                .map(|plan| Response::RemovalPlan(Box::new(plan))),
            Request::Remove(removal) => self
                .remove(host, &removal)
                .map(|removed| Response::Removed(Box::new(removed))),
            Request::Snapshots { scope } => self.snapshots(host, &scope).map(Response::Snapshots),
        }
    }

    /// Rescans `repository` soon, so the board drops what was removed.
    fn rescan(&self, repository: &Path) {
        if let Some(tracked) = self.shared().projects.get_mut(repository) {
            tracked
                .pending
                .get_or_insert_with(Default::default)
                .merge(full_change());
            tracked.urgent = true;
        }
        self.0.scanner.notify();
    }

    /// The repositories `scope` covers, read from the open project rows.
    fn resolve(&self, host: &SharedHost, scope: &Scope) -> Result<Vec<ModelProject>, String> {
        let projects = open_projects(host)?;
        let path = match scope {
            Scope::All => {
                return Ok(projects
                    .into_iter()
                    .filter(|project| project.kind == ProjectKind::Git)
                    .collect());
            }
            Scope::Project(path) => path,
        };
        let project = Self::project_at(projects, path)?
            .ok_or_else(|| format!("No open project contains {}", path.display()))?;
        if project.kind != ProjectKind::Git {
            return Err(format!("{} is not a Git project", project.name));
        }
        Ok(vec![project])
    }

    fn project_at(
        projects: Vec<ModelProject>,
        path: &Path,
    ) -> Result<Option<ModelProject>, String> {
        let repository = if projects.iter().any(|project| project.repository == path) {
            path.to_owned()
        } else if path.is_relative() {
            agent_execution::named(&projects, path)?
        } else {
            let Some(repository) = crate::project_location::place_among(path, &projects).project
            else {
                return Ok(None);
            };
            repository
        };
        Ok(projects
            .into_iter()
            .find(|project| project.repository == repository))
    }

    /// A request must not restore a closed project or an old project name
    /// after the scanner consumes its edit. Resolve outside the shared lock,
    /// then keep it from validation to the update. A later edit's scanner
    /// pass has to acquire the same lock after the update.
    fn trackable_projects(
        &self,
        track: bool,
        mut resolve: impl FnMut() -> Result<Vec<ModelProject>, String>,
    ) -> Result<(Vec<ModelProject>, MutexGuard<'_, Shared>), String> {
        loop {
            let before = self.project_generation();
            let selected = resolve();
            let mut shared = self.shared();
            if self.project_generation() != before {
                continue;
            }
            let selected = selected?;
            if track {
                let missing = selected
                    .iter()
                    .filter(|project| match shared.projects.get(&project.repository) {
                        Some(tracked) if tracked.ordinal == project.ordinal => false,
                        Some(_) => {
                            // Reject work from the previous opening as soon
                            // as we learn about the replacement.
                            shared.projects.remove(&project.repository);
                            true
                        }
                        None => true,
                    })
                    .map(|project| project.repository.as_path())
                    .collect::<Vec<_>>();
                let mut restored = BTreeMap::new();
                if !missing.is_empty() {
                    drop(shared);
                    restored = self.restore_snapshots(&missing);
                    shared = self.shared();
                    if self.project_generation() != before {
                        continue;
                    }
                    self.0.scanner.notify();
                }
                // Install a snapshot only when creating a project. Another
                // request may already have tracked it while we read the store.
                for project in &selected {
                    shared.track(
                        &project.repository,
                        &project.name,
                        project.ordinal,
                        restored.remove(project.repository.as_path()),
                    );
                }
            }
            return Ok((selected, shared));
        }
    }

    fn board(&self, host: &SharedHost, scope: &Scope, fresh: bool) -> Result<Board, String> {
        let (selected, mut shared) = self.trackable_projects(true, || self.resolve(host, scope))?;
        // Settling wakes the poller to reconsider the projects read.
        shared.read_board(&selected);
        self.settle(&selected, fresh, shared);
        Ok(self.assemble(host, &selected))
    }

    /// Waits, within a bound, for what a board of `selected` needs: each
    /// project's first scan, and with `fresh` a scan and a forge poll that
    /// start after this call.
    fn settle(&self, selected: &[ModelProject], fresh: bool, mut shared: MutexGuard<'_, Shared>) {
        let deadline = Instant::now() + if fresh { FRESH_WAIT } else { FIRST_SCAN_WAIT };
        let targets = {
            let mut targets = Vec::new();
            for project in selected {
                let Some(tracked) = shared.projects.get_mut(&project.repository) else {
                    continue;
                };
                let recent = |at: Option<Instant>| at.is_some_and(|at| at.elapsed() < FRESH_ENOUGH);
                // Waits for a scan that starts after this request: one already
                // running may have read the worktrees before the change the
                // caller wants to see.
                let rescan = fresh && !recent(tracked.last_full_scan);
                // A first scan that just failed answers with its failure.
                let first = tracked.local.is_none()
                    && !(tracked.scan_error.is_some() && recent(tracked.last_scan));
                let scan = (rescan || first).then(|| {
                    if rescan || !tracked.scanning {
                        tracked
                            .pending
                            .get_or_insert_with(Default::default)
                            .merge(full_change());
                        tracked.full |= rescan;
                    }
                    tracked.urgent = true;
                    // A first scan answers whenever it completes.
                    if rescan {
                        tracked.scans_started + 1
                    } else {
                        tracked.scans + 1
                    }
                });
                // A poll that only probed can miss what the probe can't see,
                // such as a rerun check, so only a read listing answers.
                // It runs during a rate-limit pause too: the shared budget
                // refuses the listing without asking GitHub, so a refresh
                // costs at most the conditional REST probe and answers with
                // the limit.
                let poll = (fresh
                    && tracked.forge != Forge::NotGitHub
                    && !recent(tracked.last_fresh_poll))
                .then(|| {
                    tracked.poll_requested = true;
                    tracked.fresh_requested = true;
                    tracked.polls_started + 1
                });
                // Unread, listings go stale for minutes; the first read in a
                // while refreshes them without waiting for the answer.
                if tracked.failures == 0
                    && !tracked.paused()
                    && tracked.forge != Forge::NotGitHub
                    && tracked
                        .last_poll
                        .is_some_and(|at| at.elapsed() >= forge::WATCHED_INTERVAL)
                {
                    tracked.poll_requested = true;
                }
                targets.push((project.repository.clone(), tracked.id, scan, poll));
            }
            targets
        };
        drop(shared);
        self.0.scanner.notify();
        self.0.forge.notify();
        let shared = self.shared();
        let _settled = self
            .0
            .updated
            .wait_timeout_while(
                shared,
                deadline.saturating_duration_since(Instant::now()),
                |shared| {
                    targets.iter().any(|(repository, id, scan, poll)| {
                        shared
                            .projects
                            .get(repository)
                            .filter(|tracked| tracked.id == *id)
                            .is_some_and(|tracked| {
                                scan.is_some_and(|scan| tracked.scans < scan)
                                // The forge reads a project only once it has
                                // scanned it.
                                || poll.is_some_and(|poll| {
                                    tracked.polls < poll
                                        && tracked.forge != Forge::NotGitHub
                                        && (tracked.local.is_some() || tracked.scan_error.is_none())
                                })
                            })
                    })
                },
            )
            .unwrap_or_else(|p| p.into_inner());
    }

    /// The board of `selected` from the latest facts, without waiting.
    fn assemble(&self, host: &SharedHost, selected: &[ModelProject]) -> Board {
        let shared = self.shared();
        // Take what the board needs and release the lock before reading the
        // live sessions, which takes the host lock.
        let projects = selected
            .iter()
            .filter_map(|project| {
                let tracked = shared
                    .projects
                    .get(&project.repository)
                    .filter(|tracked| tracked.ordinal == project.ordinal)?;
                Some((
                    project.repository.clone(),
                    tracked.name.clone(),
                    tracked.local.clone(),
                    tracked.scan_error.clone(),
                    tracked.forge.clone(),
                    tracked.snapshot.clone(),
                ))
            })
            .collect::<Vec<_>>();
        let pins = shared.pins.clone();
        let session_activity = shared.session_activity.clone();
        let tickets = shared.tickets.clone();
        let linear_unavailable = shared.linear_unavailable.clone();
        let stale_after_days = shared.stale_after_days;
        drop(shared);
        let sessions = live_sessions(host);
        let views = projects
            .iter()
            .map(
                |(repository, name, local, scan_error, forge, snapshot)| board::ProjectView {
                    repository,
                    name,
                    local: local.as_deref(),
                    scan_error: scan_error.as_deref(),
                    forge,
                    snapshot: snapshot.as_deref(),
                },
            )
            .collect::<Vec<_>>();
        board::assemble(
            &views,
            &board::Context {
                now_unix_ms: now_unix_ms(),
                stale_after_days,
                pins: &pins,
                session_activity: &session_activity,
                sessions: &sessions,
                tickets: &tickets,
                linear_unavailable: linear_unavailable.as_deref(),
            },
        )
    }

    /// Subscribes `client` to every board change and returns the whole board
    /// as of the revision it starts from.
    pub(super) fn watch(
        &self,
        host: &SharedHost,
        client: ClientId,
        delivery: Weak<DeliveryQueue>,
    ) -> Result<(u64, Board), String> {
        let (selected, shared) =
            self.trackable_projects(true, || self.resolve(host, &Scope::All))?;
        self.settle(&selected, false, shared);
        let mut publication = self.publication();
        publication.watchers.insert(client, delivery);
        let stale = {
            let mut shared = self.shared();
            shared.set_watching(true);
            shared.retry_failed_polls();
            shared.read_stale(Instant::now())
        };
        if stale {
            self.0.scanner.notify();
        }
        // Assembled while subscribed, so no later change can miss this
        // client; the others are sent the same board if it is new to them.
        let board = self.assemble(host, &selected);
        publication.offer(host, &board, Some(client));
        let revision = publication.revision;
        drop(publication);
        // The publisher now has a watcher to republish for.
        self.0.publisher.notify();
        self.0.forge.notify();
        Ok((revision, board))
    }

    pub(super) fn unwatch(&self, client: ClientId) {
        let mut publication = self.publication();
        if publication.watchers.remove(&client).is_none() || !publication.watchers.is_empty() {
            return;
        }
        self.shared().set_watching(false);
        drop(publication);
        self.0.forge.notify();
    }

    fn publication(&self) -> MutexGuard<'_, Publication> {
        self.0.publication.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Something the board shows may have changed: wakes requests waiting on
    /// facts and the publisher.
    fn changed(&self) {
        self.0.updated.notify_all();
        self.0.publisher.notify();
    }

    fn publish_loop(&self) {
        while let Some(observed) = self.0.publisher.observe() {
            let Some(host) = self.0.host.upgrade() else {
                break;
            };
            let started = Instant::now();
            let wait =
                super::service::attempt("Work board publishing", || Ok(self.republish(&host)))
                    .unwrap_or_else(|error| {
                        tracing::warn!(%error, "Work board publishing is temporarily unavailable");
                        REPUBLISH_RETRY
                    });
            drop(host);
            // Only a change, a new watcher or the clock moving a card wakes
            // this thread.
            self.0.publisher.wait(observed, wait);
            std::thread::sleep(PUBLISH_FLOOR.saturating_sub(started.elapsed()));
        }
    }

    /// Sends watchers the board when it changed, and says how long it may
    /// wait for the next change: until the clock moves a card, or, with
    /// nobody watching, until a watcher arrives.
    fn republish(&self, host: &SharedHost) -> Duration {
        let mut publication = self.publication();
        publication
            .watchers
            .retain(|_, delivery| delivery.strong_count() > 0);
        self.shared().set_watching(!publication.watchers.is_empty());
        if publication.watchers.is_empty() {
            publication.sent = None;
            return UNWATCHED;
        }
        let (selected, shared) =
            match self.trackable_projects(true, || self.resolve(host, &Scope::All)) {
                Ok(tracked) => tracked,
                Err(error) => {
                    tracing::debug!(%error, "the Work board could not read the open projects");
                    return REPUBLISH_RETRY;
                }
            };
        drop(shared);
        let board = self.assemble(host, &selected);
        publication.offer(host, &board, None);
        let watched = !publication.watchers.is_empty();
        self.shared().set_watching(watched);
        if !watched {
            return UNWATCHED;
        }
        let now = now_unix_ms();
        board
            .items
            .iter()
            .filter_map(|item| crate::work::column_changes_at(item, now, board.stale_after_days))
            .min()
            .map_or(UNWATCHED, |at| {
                Duration::from_millis(at.saturating_sub(now)).min(UNWATCHED)
            })
    }

    /// The one card on `board` named by `name`: its branch, its storage key or
    /// its worktree's path, absolute or, as a listing of one project shows
    /// it, relative to the project's primary checkout.
    fn card(board: &Board, name: &str) -> Result<Item, String> {
        let path = Path::new(name);
        let absolute = path
            .is_absolute()
            .then(|| path.canonicalize().ok())
            .flatten();
        // Resolve a relative name once per project. Keep the recorded spelling
        // usable even when the checkout is missing and cannot be canonicalized.
        let project_paths: HashMap<_, _> = board
            .projects
            .iter()
            .filter(|_| path.is_relative())
            .filter_map(|project| {
                let rooted = project.root.as_ref()?.join(path);
                let canonical = rooted.canonicalize().ok();
                Some((&project.repository, (rooted, canonical)))
            })
            .collect();
        let mut matches = board
            .items
            .iter()
            .filter(|item| {
                (match &item.key {
                    // The label shown for it: valid UTF-8 unchanged, and
                    // `\xNN` for each byte that is not, which no ref name
                    // can contain because Git forbids `\`.
                    crate::work::ItemKey::Branch(identity) => {
                        crate::work::branch_display(&crate::work::branch_name(identity)) == name
                    }
                    crate::work::ItemKey::Worktree(_) => item.branch.as_deref() == Some(name),
                }) || item.key.storage_key() == name
                    || item.worktree.as_ref().is_some_and(|worktree| {
                        let relative = project_paths.get(&item.project);
                        let canonical = absolute
                            .as_ref()
                            .or_else(|| relative.and_then(|(_, canonical)| canonical.as_ref()));
                        worktree.path == path
                            || relative.is_some_and(|(rooted, _)| {
                                rooted.components().eq(worktree.path.components())
                            })
                            || canonical.is_some_and(|path| {
                                worktree.path.canonicalize().is_ok_and(|card| card == *path)
                            })
                    })
            })
            .collect::<Vec<_>>();
        match matches.len() {
            0 => Err(format!("No card on the board is named {name}")),
            1 => Ok(matches.remove(0).clone()),
            count => Err(format!(
                "{count} cards are named {name}, in {}; choose one with --project",
                matches
                    .iter()
                    .map(|item| item.project_name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            )),
        }
    }

    fn pin(
        &self,
        host: &SharedHost,
        scope: &Scope,
        name: &str,
        column: Option<Column>,
    ) -> Result<Item, String> {
        let board = self.board(host, scope, false)?;
        let item = Self::card(&board, name)?;
        self.save_pin(item, column, board.stale_after_days)
            .map(|(item, _)| item)
    }

    fn exact_card(
        board: &Board,
        repository: &Path,
        key: &crate::work::ItemKey,
    ) -> Result<Item, String> {
        board
            .items
            .iter()
            .find(|item| item.project == repository && item.key == *key)
            .cloned()
            .ok_or_else(|| "This card is no longer on the Work board".into())
    }

    fn save_pin(
        &self,
        mut item: Item,
        column: Option<Column>,
        stale_after_days: u16,
    ) -> Result<(Item, u64), String> {
        // Watch assembly takes the same lock before reading pins. A board
        // with a later revision must have read this write or a later one.
        let mut publication = self.publication();
        let key = item.key.storage_key();
        self.store(|store| store.set_pin(&item.project, &key, column))
            .ok_or("The Work board store is unavailable, so pins cannot be saved")?;
        {
            let mut shared = self.shared();
            let entry = (item.project.clone(), key);
            match column {
                Some(column) => shared.pins.insert(entry, column),
                None => shared.pins.remove(&entry),
            };
        }
        let through_revision = publication.revision;
        // Several writes can restore the published board before it is read
        // again. Watchers still need a newer revision to settle those writes.
        publication.sent = None;
        drop(publication);
        self.0.publisher.notify();
        crate::work::place(&mut item, column, now_unix_ms(), stale_after_days);
        Ok((item, through_revision))
    }

    fn scan_worker(&self) {
        while let Some(job) = self.0.jobs.next() {
            let started = Instant::now();
            let result = super::service::attempt("Work board scan", || {
                scan::scan(scan::Input {
                    id: job.id,
                    repository: &job.repository,
                    previous: job.previous.as_deref(),
                    change: &job.change,
                    full: job.full,
                    in_use: &job.in_use,
                    hints: &job.hints,
                    now_unix_ms: now_unix_ms(),
                    cancellation: &self.0.cancellation,
                })
            });
            tracing::debug!(
                repository = %job.repository.display(),
                elapsed_ms = started.elapsed().as_millis() as u64,
                ok = result.is_ok(),
                "Work board scan"
            );
            self.publish(job, result);
        }
    }

    /// Makes a scan's result the project's, then forgets the pins of cards it
    /// proves gone once Git and the forge both answered.
    fn publish(&self, job: Job, result: Result<scan::Local, String>) {
        let mut shared = self.shared();
        // A project closed, or closed and reopened, while it was scanned.
        let Some(tracked) = shared
            .projects
            .get_mut(&job.repository)
            .filter(|tracked| tracked.id == job.id)
        else {
            return;
        };
        let first = tracked.local.is_none();
        tracked.scanning = false;
        tracked.scans = job.sequence;
        tracked.last_scan = Some(Instant::now());
        let projection_changed = match result {
            Ok(local) => {
                let changed =
                    conversations::checkout_facts_changed(tracked.local.as_deref(), &local);
                tracked.scan_error = None;
                tracked.local = Some(Arc::new(local));
                if job.full {
                    tracked.last_full_scan = tracked.last_scan;
                }
                changed
            }
            Err(error) => {
                tracing::debug!(%error, project = %tracked.name, "Work board scan failed");
                tracked.scan_error = Some(error);
                tracked
                    .pending
                    .get_or_insert_with(Default::default)
                    .merge(job.change);
                tracked.full |= job.full;
                false
            }
        };
        let settled = tracked.scan_error.is_none()
            && matches!(
                tracked.forge,
                Forge::Synced { error: None, .. } | Forge::NotGitHub
            );
        let tracked = &shared.projects[&job.repository];
        let stale = if settled {
            shared
                .pins
                .keys()
                .filter(|(project, item)| *project == job.repository && !tracked.live_pin(item))
                .map(|(_, item)| item.clone())
                .collect::<BTreeSet<_>>()
        } else {
            BTreeSet::new()
        };
        shared
            .pins
            .retain(|(project, item), _| *project != job.repository || !stale.contains(item));
        drop(shared);
        if !stale.is_empty() {
            self.store(|store| store.retain_pins(&job.repository, |item| !stale.contains(item)));
        }
        self.changed();
        if projection_changed {
            self.projection_changed();
        }
        if first {
            // The forge needs a checkout to resolve the repository from.
            self.0.forge.notify();
        }
        // New plans for the watcher, and changes that waited for this scan.
        self.0.scanner.notify();
    }

    fn scan_loop(&self, preference: StalePreference) {
        let signal = Arc::downgrade(&self.0);
        let monitor = git_watch::Monitor::start(move || {
            if let Some(inner) = signal.upgrade() {
                inner.scanner.notify();
            }
        })
        .inspect_err(|error| {
            tracing::warn!(%error, "the Work board will poll every project instead of watching");
        })
        .ok();
        let mut scanner = Scanner {
            monitor,
            preference,
            settings_checked: Some(Instant::now()),
            ..Scanner::default()
        };
        while let Some(observed) = self.0.scanner.observe() {
            let Some(host) = self.0.host.upgrade() else {
                break;
            };
            let started = Instant::now();
            let delay =
                super::service::attempt("Work board scanning", || Ok(scanner.tick(self, &host)))
                    .unwrap_or_else(|error| {
                        tracing::warn!(%error, "Work board scanning is temporarily unavailable");
                        Duration::from_secs(5)
                    });
            drop(host);
            self.0.scanner.wait(observed, delay);
            // The watcher wakes this thread per event batch; a build writing
            // thousands of files costs one pass per floor, not one per batch.
            std::thread::sleep(TICK_FLOOR.saturating_sub(started.elapsed()));
        }
    }

    fn forge_loop(&self) {
        let mut tickets = tickets::Memory::default();
        while let Some(observed) = self.0.forge.observe() {
            let delay = super::service::attempt("Work board forge polling", || {
                Ok(self.forge_tick(&mut tickets, forge::poll))
            })
            .unwrap_or_else(|error| {
                tracing::warn!(%error, "Work board forge polling is temporarily unavailable");
                Duration::from_secs(30)
            });
            self.0.forge.wait(observed, delay);
        }
    }

    fn forge_tick(
        &self,
        tickets: &mut tickets::Memory,
        mut poll: impl FnMut(
            &forge::Target,
            &mut forge::Memory,
            forge::Freshness,
            &CancellationToken,
        ) -> forge::Outcome,
    ) -> Duration {
        let now = Instant::now();
        let due = {
            let mut shared = self.shared();
            let watching = shared.watching;
            shared
                .projects
                .iter_mut()
                .filter(|(_, tracked)| tracked.forge_due(now))
                .filter_map(|(repository, tracked)| {
                    // The checkout `gh` resolves from comes from a scan.
                    let local = tracked.local.as_ref()?;
                    let target = forge::Target {
                        repository: repository.clone(),
                        root: local.root.clone().or_else(|| {
                            local
                                .worktrees
                                .first()
                                .map(|worktree| worktree.path.clone())
                        }),
                        checked_out: local
                            .worktrees
                            .iter()
                            .filter_map(|worktree| {
                                Some((
                                    worktree.path.clone(),
                                    crate::work::branch_name(worktree.branch.as_deref()?)
                                        .to_str()?
                                        .to_owned(),
                                    worktree.head.as_ref()?.oid.clone(),
                                ))
                            })
                            .collect(),
                    };
                    // A request made while this poll runs wants the next one.
                    let requested = tracked.poll_requested;
                    tracked.poll_requested = false;
                    let freshness = if std::mem::take(&mut tracked.fresh_requested) {
                        forge::Freshness::Fresh
                    } else if tracked.being_read(watching) {
                        forge::Freshness::Watched
                    } else {
                        forge::Freshness::Unwatched
                    };
                    tracked.polls_started += 1;
                    Some((
                        tracked.id,
                        target,
                        tracked.polls_started,
                        requested,
                        freshness,
                    ))
                })
                .collect::<Vec<_>>()
        };
        for (id, target, sequence, requested, freshness) in due {
            if self.0.cancellation.is_cancelled() {
                break;
            }
            let (mut memory, previous_snapshot, snapshot_dirty, last_activity_write) = {
                let mut shared = self.shared();
                let listings = shared.listings.clone();
                let Some(tracked) = shared
                    .projects
                    .get_mut(&target.repository)
                    .filter(|tracked| tracked.id == id)
                else {
                    continue;
                };
                // The last reader can leave while an earlier repository in
                // this wave is being read. Its new idle deadline applies to
                // queued polls too; explicit freshness requests still run.
                if !requested && !tracked.forge_due(Instant::now()) {
                    continue;
                }
                (
                    std::mem::replace(&mut tracked.memory, forge::Memory::with_listings(listings)),
                    tracked.snapshot.clone(),
                    tracked.forge_snapshot_dirty,
                    tracked.last_forge_activity_write,
                )
            };
            let outcome = poll(&target, &mut memory, freshness, &self.0.cancellation);
            let synced_at = now_unix_ms();
            let listing_changed = matches!(
                &outcome,
                forge::Outcome::Synced(snapshot) if previous_snapshot.as_deref() != Some(snapshot)
            );
            let snapshot_dirty = snapshot_dirty || listing_changed;
            let serialized = match &outcome {
                forge::Outcome::Synced(snapshot) if snapshot_dirty => serde_json::to_string(snapshot)
                    .inspect_err(|error| tracing::warn!(%error, "the Work board forge snapshot could not be serialized"))
                    .ok(),
                _ => None,
            };
            let stamp_activity = matches!(&outcome, forge::Outcome::Synced(_))
                && !snapshot_dirty
                && last_activity_write.is_none_or(|at| at.elapsed() >= FORGE_ACTIVITY_STAMP);
            let mut shared = self.shared();
            let watching = shared.watching;
            // A project closed, or closed and reopened, while it was polled.
            let Some(tracked) = shared
                .projects
                .get_mut(&target.repository)
                .filter(|tracked| tracked.id == id)
            else {
                continue;
            };
            tracked.memory = memory;
            tracked.forge_snapshot_dirty = snapshot_dirty;
            tracked.polls = sequence;
            tracked.last_poll = Some(Instant::now());
            if freshness == forge::Freshness::Fresh {
                tracked.last_fresh_poll = tracked.last_poll;
            }
            let previous_forge = tracked.forge.clone();
            let hints = Arc::clone(&tracked.hints);
            tracked.polled(outcome, synced_at, watching);
            if !Arc::ptr_eq(&hints, &tracked.hints) {
                self.0.scanner.notify();
            }
            // An inspector dates the pull requests it takes from the listing
            // by its sync; other projects' syncs leave conversation facts be.
            let projection_changed = listing_changed
                || match (&previous_forge, &tracked.forge) {
                    (
                        Forge::Synced {
                            at_unix_ms: synced_before,
                            error: before,
                        },
                        Forge::Synced {
                            at_unix_ms: synced_after,
                            error: after,
                        },
                    ) => {
                        before != after
                            || (tracked.conversation_watched && synced_before != synced_after)
                    }
                    _ => previous_forge != tracked.forge,
                };
            let recovered = listing_recovered(&previous_forge, &tracked.forge);
            drop(shared);
            self.changed();
            if recovered {
                self.listing_recovered();
            }
            if projection_changed {
                self.projection_changed();
            }
            if serialized.is_some() || stamp_activity {
                self.persist_forge_poll(&target.repository, id, synced_at, serialized.as_deref());
            }
        }

        // Tickets are resolved only while someone reads the board, so the
        // daemon never reaches for Linear credentials unattended.
        let wanted = {
            let shared = self.shared();
            shared
                .board_being_read()
                .then(|| (shared.wanted_tickets(), shared.tickets.clone()))
        };
        if let Some((wanted, shown)) = wanted {
            let round = tickets::resolve(&wanted, &shown, tickets, &self.0.cancellation);
            for (reference, ticket) in &round.resolved {
                self.store(|store| store.save_ticket(reference, ticket));
            }
            for reference in &round.gone {
                self.store(|store| store.forget_ticket(reference));
            }
            // Only tickets no card shows yet are missing for want of Linear.
            let unavailable = tickets.unavailable_for(
                &wanted
                    .into_iter()
                    .filter(|reference| !shown.contains_key(&reference.id))
                    .collect(),
            );
            let mut shared = self.shared();
            let changed = round
                .resolved
                .iter()
                .any(|(reference, ticket)| shared.tickets.get(reference) != Some(ticket))
                || !round.gone.is_empty()
                || shared.linear_unavailable != unavailable;
            for reference in &round.gone {
                shared.tickets.remove(reference);
            }
            shared.tickets.extend(round.resolved);
            shared.linear_unavailable = unavailable;
            drop(shared);
            if changed {
                self.changed();
            }
        }

        let shared = self.shared();
        shared
            .projects
            .values()
            .map(|tracked| {
                if tracked.local.is_none() {
                    // Waits for the scan, which wakes this thread.
                    Duration::from_secs(60)
                } else {
                    let wait = tracked.next_poll.saturating_duration_since(Instant::now());
                    // This sleep stops counting while the machine is
                    // suspended, and the reset doesn't, so look again each
                    // minute while a rate limit pauses the project.
                    if tracked.paused_until.is_some() {
                        wait.min(PAUSED_WAKE)
                    } else {
                        wait
                    }
                }
            })
            .min()
            .unwrap_or(Duration::from_secs(60))
            .clamp(Duration::from_secs(1), Duration::from_secs(30 * 60))
    }

    fn persist_forge_poll(
        &self,
        repository: &Path,
        id: ProjectId,
        synced_at: u64,
        serialized: Option<&str>,
    ) {
        let saved = self.store(|store| {
            // Recheck after waiting for the store. A close that happens
            // after this check stamps and prunes under the same store lock.
            let still_open = self
                .shared()
                .projects
                .get(repository)
                .is_some_and(|tracked| tracked.id == id);
            if !still_open {
                return Ok(false);
            }
            if let Some(serialized) = serialized {
                store.save_forge_snapshot(repository, synced_at, serialized)?;
            } else {
                store.mark_forge_snapshots_active(std::iter::once(repository), synced_at)?;
            }
            Ok(true)
        });
        if saved == Some(true)
            && let Some(tracked) = self
                .shared()
                .projects
                .get_mut(repository)
                .filter(|tracked| tracked.id == id)
        {
            tracked.forge_snapshot_dirty = false;
            tracked.last_forge_activity_write = Some(Instant::now());
        }
    }
}

/// State only the scanner thread touches.
#[derive(Default)]
struct Scanner {
    monitor: Option<git_watch::Monitor>,
    configured: BTreeMap<ProjectId, ConfiguredWatch>,
    /// When each worktree's agent activity was last written down.
    stamped: HashMap<PathBuf, Instant>,
    /// The live sessions as last sampled.
    sessions: Vec<board::LiveSession>,
    sampled: Option<Instant>,
    preference: StalePreference,
    settings_checked: Option<Instant>,
    project_generation: u64,
    project_retry: Option<Instant>,
}

struct ConfiguredWatch {
    plan: Arc<git_watch::Project>,
    scan: u64,
    attempted: Instant,
}

impl Scanner {
    fn tick(&mut self, handle: &Handle, host: &SharedHost) -> Duration {
        let now = Instant::now();
        let generation = handle.project_generation();
        if generation != self.project_generation
            || self.project_retry.is_some_and(|retry| retry <= now)
        {
            self.project_generation = generation;
            self.project_retry = Some(now + PROJECT_RETRY);
            if self.refresh_projects(handle, host) {
                self.project_retry = None;
            }
        }
        if self
            .settings_checked
            .is_none_or(|checked| checked.elapsed() >= SETTINGS_REFRESH)
        {
            self.settings_checked = Some(now);
            let days = self
                .preference
                .read(crate::instance::settings_path().as_deref());
            let mut shared = handle.shared();
            if shared.stale_after_days != days {
                shared.stale_after_days = days;
                drop(shared);
                handle.0.publisher.notify();
                handle.projection_changed();
            }
        }
        self.drain(handle);
        if self
            .sampled
            .is_none_or(|sampled| sampled.elapsed() >= Self::sample_interval(handle))
        {
            self.sampled = Some(now);
            self.sample(handle, host);
        }
        self.dispatch(handle);
        self.configure(handle);
        self.next(handle)
    }

    /// Tracks the open Git projects, forgetting closed ones.
    fn refresh_projects(&self, handle: &Handle, host: &SharedHost) -> bool {
        let (projects, mut shared) =
            match handle.trackable_projects(true, || handle.resolve(host, &Scope::All)) {
                Ok(tracked) => tracked,
                Err(error) => {
                    tracing::debug!(%error, "the Work board could not read the open projects");
                    return false;
                }
            };
        let mut active: BTreeSet<_> = projects
            .into_iter()
            .map(|project| project.repository)
            .collect();
        let mut closed = Vec::new();
        shared.projects.retain(|repository, _| {
            let open = active.contains(repository);
            if !open {
                closed.push(repository.clone());
            }
            open
        });
        drop(shared);
        handle.store(|store| {
            // A board read can track a project while the scanner waits for
            // the store. Protect those projects from eviction too.
            active.extend(handle.shared().projects.keys().cloned());
            store.mark_forge_snapshots_active(
                active
                    .iter()
                    .map(PathBuf::as_path)
                    .chain(closed.iter().map(PathBuf::as_path)),
                now_unix_ms(),
            )?;
            store.prune_forge_snapshots(active.iter().map(PathBuf::as_path))
        });
        // A request may already have adopted a new name or project. The
        // committed change still needs to reach the board and conversations.
        handle.changed();
        handle.projection_changed();
        true
    }

    fn drain(&mut self, handle: &Handle) {
        let Some(monitor) = &self.monitor else {
            return;
        };
        let changes = monitor.drain();
        if changes.is_empty() {
            return;
        }
        let mut shared = handle.shared();
        for tracked in shared.projects.values_mut() {
            let Some(change) = changes.get(&tracked.id) else {
                continue;
            };
            if let Some(covered) = change.coverage {
                tracked.covered = covered;
                tracked.watch_recoverable = change.recoverable;
                tracked.unwatched.clone_from(&change.unwatched);
            }
            if let Some(error) = &change.error {
                tracing::debug!(%error, project = %tracked.name, "the Work board polls this project");
            }
            if !change.worktrees.is_empty()
                || change.references
                || change.topology
                || change.membership
            {
                let mut change = change.clone();
                change.coverage = None;
                change.error = None;
                tracked
                    .pending
                    .get_or_insert_with(Default::default)
                    .merge(change);
            }
        }
    }

    /// Notes which worktrees live sessions run in, whose files are then
    /// watched first, and which of them agents are working in now. The
    /// working stamp outlives the session, so a card keeps its place after
    /// the agent finishes. Wakes the publisher when what the board shows of
    /// the sessions changed.
    fn sample(&mut self, handle: &Handle, host: &SharedHost) {
        let sessions = live_sessions(host);
        let now = now_unix_ms();
        let mut shared = handle.shared();
        let worktrees = shared
            .projects
            .values()
            .filter_map(|tracked| tracked.local.as_ref())
            .flat_map(|local| local.worktrees.iter().map(|worktree| worktree.path.clone()))
            .collect::<Vec<_>>();
        let mut stamps = Vec::new();
        let mut in_use = BTreeSet::new();
        let mut working = false;
        for session in &sessions {
            let Some(worktree) = worktrees
                .iter()
                .filter(|worktree| session.directory.starts_with(worktree))
                .max_by_key(|worktree| worktree.components().count())
            else {
                continue;
            };
            in_use.insert(worktree.clone());
            if session.state != ActivityState::Working && !session.state.waits_on_user() {
                continue;
            }
            working = true;
            shared.session_activity.insert(worktree.clone(), now);
            if self
                .stamped
                .get(worktree)
                .is_none_or(|stamped| stamped.elapsed() >= SESSION_STAMP)
            {
                self.stamped.insert(worktree.clone(), Instant::now());
                stamps.push((worktree.clone(), now));
            }
        }
        // A worktree a session started or ended in is planned again, so its
        // files are watched while it is in use.
        if in_use != *shared.in_use {
            let moved = in_use
                .symmetric_difference(&shared.in_use)
                .cloned()
                .collect::<BTreeSet<_>>();
            for tracked in shared.projects.values_mut() {
                if tracked
                    .local
                    .iter()
                    .flat_map(|local| &local.worktrees)
                    .any(|worktree| moved.contains(&worktree.path))
                {
                    tracked.pending.get_or_insert_with(Default::default);
                }
            }
            shared.in_use = Arc::new(in_use);
        }
        let horizon =
            now.saturating_sub(u64::from(crate::work::MAX_STALE_AFTER_DAYS) * crate::work::DAY_MS);
        shared.session_activity.retain(|_, at| *at >= horizon);
        drop(shared);
        if working || sessions != self.sessions {
            handle.0.publisher.notify();
        }
        self.sessions = sessions;
        self.stamped
            .retain(|_, stamped| stamped.elapsed() < SESSION_STAMP);
        if !stamps.is_empty() {
            handle.store(|store| store.record_session_activity(&stamps, horizon));
        }
    }

    /// Hands due scans to the workers. A project already scanning keeps its
    /// changes pending for the next one.
    fn dispatch(&mut self, handle: &Handle) {
        let jobs = {
            let mut shared = handle.shared();
            shared.queue_polls(Instant::now());
            let in_use = shared.in_use.clone();
            shared
                .projects
                .iter_mut()
                .filter(|(_, tracked)| {
                    !tracked.scanning
                        && tracked.pending.is_some()
                        && (tracked.urgent
                            || tracked
                                .last_scan
                                .is_none_or(|last| last.elapsed() >= tracked.spacing()))
                })
                .map(|(repository, tracked)| {
                    tracked.scanning = true;
                    tracked.urgent = false;
                    tracked.scans_started += 1;
                    Job {
                        repository: repository.clone(),
                        id: tracked.id,
                        previous: tracked.local.clone(),
                        change: tracked.pending.take().unwrap_or_default(),
                        full: std::mem::take(&mut tracked.full),
                        in_use: in_use.clone(),
                        hints: tracked.hints.clone(),
                        sequence: tracked.scans_started,
                    }
                })
                .collect::<Vec<_>>()
        };
        handle.0.jobs.push(jobs);
    }

    /// Hands the watcher every project's current plan.
    fn configure(&mut self, handle: &Handle) {
        let Some(monitor) = &self.monitor else {
            return;
        };
        let plans = handle
            .shared()
            .projects
            .values()
            .filter_map(|tracked| {
                let plan = tracked.local.as_ref()?.plan.clone()?;
                Some((
                    tracked.id,
                    (
                        plan,
                        tracked.scans,
                        !tracked.covered
                            && tracked.watch_recoverable
                            && tracked.scan_error.is_none(),
                    ),
                ))
            })
            .collect::<BTreeMap<_, _>>();
        // A plan read again the same asks for the same watches: the index
        // identity it also carries only saves its next census read.
        let unchanged = plans.len() == self.configured.len()
            && plans.iter().all(|(id, (plan, scan, retry))| {
                self.configured.get(id).is_some_and(|configured| {
                    (Arc::ptr_eq(&configured.plan, plan) || configured.plan == *plan)
                        && (!retry
                            || *scan == configured.scan
                            || configured.attempted.elapsed() < ACTIVE_POLL)
                })
            });
        if !unchanged {
            // A failed native registration can recover without another
            // filesystem event. Reuse the completed fallback scan's plan, but
            // retry no faster than active polling. Coverage acknowledgements
            // and idle coordinator wakes alone must not create a registration
            // loop, and a plan that is polled by design is never retried.
            monitor.configure(plans.values().map(|(plan, _, _)| plan.clone()).collect());
            let attempted = Instant::now();
            self.configured = plans
                .into_iter()
                .map(|(id, (plan, scan, _))| {
                    (
                        id,
                        ConfiguredWatch {
                            plan,
                            scan,
                            attempted,
                        },
                    )
                })
                .collect();
        }
    }

    /// How often sessions are sampled: sooner while a window shows them.
    fn sample_interval(handle: &Handle) -> Duration {
        if handle.shared().watching {
            WATCHED_SAMPLE
        } else {
            SESSION_SAMPLE
        }
    }

    /// How long the scanner may sleep before something is due.
    fn next(&self, handle: &Handle) -> Duration {
        let sample = Self::sample_interval(handle);
        let shared = handle.shared();
        let mut next = sample.saturating_sub(
            self.sampled
                .map_or(Duration::ZERO, |sampled| sampled.elapsed()),
        );
        next = next.min(
            SETTINGS_REFRESH.saturating_sub(
                self.settings_checked
                    .map_or(Duration::ZERO, |checked| checked.elapsed()),
            ),
        );
        if let Some(retry) = self.project_retry {
            next = next.min(retry.saturating_duration_since(Instant::now()));
        }
        if let Some(scan) = shared.until_scan(Instant::now()) {
            next = next.min(scan);
        }
        next.max(Duration::from_millis(100))
    }
}

#[cfg(test)]
mod watch_recovery_tests;

#[cfg(test)]
mod tests {
    use super::*;

    /// A listing of one project shows a worktree relative to its primary
    /// checkout, so that path names the card from any directory; a branch
    /// shared across projects still needs one.
    #[test]
    fn a_card_is_named_by_its_worktree_relative_to_the_primary_checkout() {
        let card = |project: &str, branch: &str, path: &str| {
            serde_json::from_value::<crate::work::Item>(serde_json::json!({
                "project": format!("/{project}/.git"),
                "project_name": project,
                "key": {"branch": branch},
                "branch": branch,
                "worktree": {
                    "path": path,
                    "primary": false,
                    "locked": false,
                    "created_at_unix_ms": null
                },
                "head": null,
                "comparison": null,
                "dirty": null,
                "pull_request": null,
                "linear": null,
                "sessions": [],
                "last_activity": null,
                "error": null,
                "column": "landed",
                "derived": "landed",
                "pinned": false
            }))
            .unwrap()
        };
        let project = |name: &str| crate::work::Project {
            repository: format!("/{name}/.git").into(),
            name: name.into(),
            root: Some(format!("/{name}").into()),
            base: None,
            scanned_at_unix_ms: None,
            scan_error: None,
            forge: Forge::NotGitHub,
        };
        let board = Board {
            generated_at_unix_ms: 0,
            stale_after_days: 7,
            projects: vec![project("app"), project("docs")],
            items: vec![
                card("app", "fix", "/app/.worktrees/fix"),
                card("docs", "fix", "/docs/.worktrees/fix"),
                card("docs", "other", "/elsewhere/other"),
            ],
            linear_unavailable: None,
        };
        let missing = crate::work::ItemKey::Worktree("/missing".into());
        let mut replaced = board.clone();
        replaced.items[0].key = crate::work::ItemKey::Worktree("/replacement".into());
        replaced.items[0].branch = Some(missing.storage_key());
        assert!(
            Handle::card(&replaced, &missing.storage_key()).is_ok(),
            "the CLI still resolves aliases"
        );
        assert!(
            Handle::exact_card(&replaced, Path::new("/app/.git"), &missing).is_err(),
            "a board intent cannot fall through to a branch alias"
        );
        assert_eq!(
            Handle::exact_card(
                &board,
                Path::new("/docs/.git"),
                &crate::work::ItemKey::Branch("fix".into())
            )
            .unwrap()
            .project,
            Path::new("/docs/.git")
        );
        let named = |name: &str| Handle::card(&board, name).map(|item| item.worktree.unwrap().path);
        assert_eq!(
            named(".worktrees/fix").unwrap_err(),
            "2 cards are named .worktrees/fix, in app, docs; choose one with --project"
        );
        let app = Board {
            projects: vec![project("app")],
            items: board.items[..1].to_vec(),
            ..board.clone()
        };
        assert_eq!(
            Handle::card(&app, "./.worktrees/fix")
                .unwrap()
                .branch
                .as_deref(),
            Some("fix")
        );
        assert_eq!(named("other").unwrap(), Path::new("/elsewhere/other"));
        assert!(named("worktrees/fix").is_err());
    }

    #[test]
    fn work_project_reads_skip_unrelated_view_history() {
        use crate::workspace_model::ModelEdit;

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("registry.sqlite3");
        let mut registry = super::super::model::Registry::at(&path).unwrap();
        let repo = directory.path().join("repo");
        let folder = directory.path().join("folder");
        for (repository, name, kind) in [
            (&repo, "Repo", ProjectKind::Git),
            (&folder, "Folder", ProjectKind::Folder),
        ] {
            registry
                .apply(&ModelEdit::OpenProject {
                    repository: repository.clone(),
                    name: name.into(),
                    kind,
                })
                .unwrap();
        }

        // A project read has no reason to decode an unrelated pane tombstone.
        let db = rusqlite::Connection::open(path).unwrap();
        let scope: i64 = db
            .query_row(
                "INSERT INTO view_scopes(repository, worktree, revision) VALUES (?1, ?1, 0)
                 RETURNING id",
                [folder.to_str().unwrap()],
                |row| row.get(0),
            )
            .unwrap();
        db.execute(
            "INSERT INTO retired_panes(scope, pane, ordinal, retired_at_unix_ms)
             VALUES (?1, 'unreadable', 1, 0)",
            [scope],
        )
        .unwrap();
        assert!(registry.model().is_err());

        let host = super::super::service::test_host();
        host.services()
            .set_execution_registry(Some(Arc::new(Mutex::new(registry))));
        let handle = Handle::idle(Arc::downgrade(&host));
        for scope in [
            Scope::All,
            Scope::Project(repo.clone()),
            Scope::Project("rEpO".into()),
        ] {
            assert_eq!(
                handle.resolve(&host, &scope).unwrap(),
                vec![ModelProject {
                    repository: repo.clone(),
                    name: "Repo".into(),
                    kind: ProjectKind::Git,
                    ordinal: 1
                }]
            );
        }
        assert_eq!(
            handle.resolve(&host, &Scope::Project(folder)).unwrap_err(),
            "Folder is not a Git project"
        );
        assert!(Scanner::default().refresh_projects(&handle, &host));
        assert_eq!(
            handle.shared().projects.keys().collect::<Vec<_>>(),
            vec![&repo]
        );
    }

    #[test]
    fn work_scanner_reads_projects_on_committed_changes() {
        use crate::workspace_model::ModelEdit;

        let directory = tempfile::tempdir().unwrap();
        let registry = Arc::new(Mutex::new(
            super::super::model::Registry::at(&directory.path().join("registry.sqlite3")).unwrap(),
        ));
        let host = super::super::service::test_host();
        let handle = Handle::idle(Arc::downgrade(&host));
        {
            let state = host.lock().unwrap();
            state.services.set_work(Some(handle.clone()));
            state
                .services
                .set_execution_registry(Some(registry.clone()));
        }
        let mut scanner = Scanner {
            settings_checked: Some(Instant::now()),
            ..Scanner::default()
        };
        let project = directory.path().join("repo");
        let edit = |edit| {
            let applied = registry.lock().unwrap().apply_delta(&edit).unwrap();
            assert!(applied.changed);
            host.lock().unwrap().announce_model_edit(
                0,
                applied.receipt.sequence,
                &edit,
                &applied.receipt.effects,
            );
        };
        scanner.tick(&handle, &host);
        assert!(handle.shared().projects.is_empty());
        edit(ModelEdit::OpenProject {
            repository: project.clone(),
            name: "Repo".into(),
            kind: ProjectKind::Git,
        });
        assert_ne!(scanner.project_generation, handle.project_generation());
        scanner.tick(&handle, &host);
        assert_eq!(handle.shared().projects[&project].name, "Repo");
        assert_eq!(scanner.project_generation, handle.project_generation());

        // With no project edge, a later scanner tick needs no registry read.
        host.services().set_execution_registry(None);
        scanner.tick(&handle, &host);
        assert!(scanner.project_retry.is_none());
        host.services()
            .set_execution_registry(Some(registry.clone()));

        let mut first_read = true;
        let (selected, shared) = handle
            .trackable_projects(true, || {
                let selected = handle.resolve(&host, &Scope::All);
                if std::mem::take(&mut first_read) {
                    // An older board request may have resolved its project just
                    // before the close and resumed after the scanner applied it.
                    edit(ModelEdit::CloseProject {
                        repository: project.clone(),
                    });
                    scanner.tick(&handle, &host);
                }
                selected
            })
            .unwrap();
        assert!(
            selected.is_empty(),
            "discard the pre-close project snapshot"
        );
        assert!(shared.projects.is_empty());
    }

    #[test]
    fn work_settings_snapshot_follows_replacement_and_deletion() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.toml");
        let replacement = directory.path().join("settings.new");
        let mut preference = StalePreference::default();
        std::fs::write(&path, "work_stale_after_days = 14\n").unwrap();
        assert_eq!(preference.read(Some(&path)), 14);
        assert!(preference.cached.is_some());
        assert_eq!(preference.read(Some(&path)), 14);
        std::fs::write(&replacement, "work_stale_after_days = 21\n").unwrap();
        std::fs::rename(&replacement, &path).unwrap();
        assert_eq!(preference.read(Some(&path)), 21);
        std::fs::remove_file(&path).unwrap();
        assert_eq!(
            preference.read(Some(&path)),
            crate::work::DEFAULT_STALE_AFTER_DAYS
        );
        assert!(preference.cached.is_none());
    }

    fn test_project(repository: &str) -> ModelProject {
        ModelProject {
            repository: repository.into(),
            name: "repo".into(),
            kind: ProjectKind::Git,
            ordinal: 0,
        }
    }

    fn polling_handle() -> Handle {
        Handle::idle(Weak::new())
    }

    #[cfg(target_os = "linux")] // Writes on-disk ref names that APFS rejects.
    fn non_utf8_branch_work_cards(previous_scan: bool) {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

        fn git(root: &Path, arguments: impl IntoIterator<Item = impl AsRef<OsStr>>) -> String {
            let output = std::process::Command::new("git")
                .arg("-C")
                .arg(root)
                .args([
                    "-c",
                    "user.name=Test",
                    "-c",
                    "user.email=test@example.invalid",
                ])
                .args(["-c", "commit.gpgsign=false"])
                .args(arguments)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env_remove("GIT_DIR")
                .env_remove("GIT_WORK_TREE")
                .env_remove("GIT_INDEX_FILE")
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            String::from_utf8(output.stdout).unwrap().trim().to_owned()
        }

        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("repo");
        let linked = directory.path().join("linked");
        std::fs::create_dir(&root).unwrap();
        git(&root, ["init", "-q", "-b", "main"]);
        git(&root, ["commit", "-q", "--allow-empty", "-m", "initial"]);
        git(
            &root,
            [
                "worktree",
                "add",
                "-q",
                "-b",
                "feature",
                linked.to_str().unwrap(),
            ],
        );
        let repository = root.join(".git");
        let handle = polling_handle();
        handle.shared().track(&repository, "repo", 0, None).forge = Forge::NotGitHub;
        let refresh = || {
            let job = {
                let mut shared = handle.shared();
                let tracked = shared.projects.get_mut(&repository).unwrap();
                tracked.scans_started += 1;
                Job {
                    repository: repository.clone(),
                    id: tracked.id,
                    previous: tracked.local.clone(),
                    change: full_change(),
                    full: true,
                    in_use: Arc::default(),
                    hints: tracked.hints.clone(),
                    sequence: tracked.scans_started,
                }
            };
            let result = scan::scan(scan::Input {
                id: job.id,
                repository: &job.repository,
                previous: job.previous.as_deref(),
                change: &job.change,
                full: job.full,
                in_use: &job.in_use,
                hints: &job.hints,
                now_unix_ms: now_unix_ms(),
                cancellation: &handle.0.cancellation,
            });
            handle.publish(job, result);
        };
        if previous_scan {
            refresh();
            assert!(handle.shared().projects[&repository].local.is_some());
        }

        let legacy_name = OsStr::from_bytes(b"legacy-\xff");
        let legacy_ref = OsStr::from_bytes(b"refs/heads/legacy-\xff");
        let literal_name = "legacy-\u{fffd}";
        git(
            &root,
            [OsStr::new("update-ref"), legacy_ref, OsStr::new("HEAD")],
        );
        git(&root, ["branch", literal_name]);
        let legacy = directory.path().join("legacy");
        let literal = directory.path().join("literal");
        git(
            &root,
            [
                OsStr::new("worktree"),
                OsStr::new("add"),
                OsStr::new("-q"),
                legacy.as_os_str(),
                legacy_name,
            ],
        );
        git(
            &root,
            [
                "worktree",
                "add",
                "-q",
                literal.to_str().unwrap(),
                literal_name,
            ],
        );
        git(
            &legacy,
            ["commit", "-q", "--allow-empty", "-m", "legacy work"],
        );
        git(
            &legacy,
            ["commit", "-q", "--allow-empty", "-m", "more legacy work"],
        );
        git(
            &literal,
            ["commit", "-q", "--allow-empty", "-m", "literal work"],
        );
        git(
            &literal,
            ["commit", "-q", "--allow-empty", "-m", "more literal work"],
        );
        git(
            &literal,
            ["commit", "-q", "--allow-empty", "-m", "third literal work"],
        );
        let legacy_head = git(&legacy, ["rev-parse", "HEAD"]);
        let literal_head = git(&literal, ["rev-parse", "HEAD"]);
        assert_ne!(legacy_head, literal_head);
        std::fs::write(legacy.join("legacy.txt"), "legacy work\n").unwrap();
        std::fs::write(literal.join("literal.txt"), "literal work\n").unwrap();
        std::fs::write(literal.join("another.txt"), "more literal work\n").unwrap();
        let key = crate::github::GitHubRepoKey::new("github.com", None, "me", "repo").unwrap();
        let snapshot =
            forge::Snapshot {
                repository: key.clone(),
                remotes: vec![key],
                pull_requests: vec![serde_json::from_value(serde_json::json!({
                "number": 7, "title": "Literal branch PR", "state": "OPEN", "isDraft": false,
                "headRefName": literal_name, "headRefOid": literal_head,
                "headRepository": {"name": "repo"}, "headRepositoryOwner": {"login": "me"},
                "baseRefName": "main", "updatedAt": "2026-10-01T00:00:00Z",
                "url": "https://github.com/me/repo/pull/7"
            })).unwrap()],
                others: BTreeMap::new(),
                read: None,
                others_read: BTreeMap::new(),
            };
        handle.shared().projects.get_mut(&repository).unwrap().hints = Arc::new(snapshot.hints());
        git(
            &linked,
            ["commit", "-q", "--allow-empty", "-m", "feature work"],
        );
        let head = git(&linked, ["rev-parse", "HEAD"]);
        std::fs::write(root.join("primary.txt"), "primary work\n").unwrap();
        std::fs::write(linked.join("feature.txt"), "linked work\n").unwrap();
        refresh();

        let shared = handle.shared();
        let tracked = &shared.projects[&repository];
        let board = board::assemble(
            &[board::ProjectView {
                repository: &repository,
                name: &tracked.name,
                local: tracked.local.as_deref(),
                scan_error: tracked.scan_error.as_deref(),
                forge: &tracked.forge,
                snapshot: Some(&snapshot),
            }],
            &board::Context {
                now_unix_ms: now_unix_ms(),
                stale_after_days: shared.stale_after_days,
                pins: &shared.pins,
                session_activity: &shared.session_activity,
                sessions: &[],
                tickets: &shared.tickets,
                linear_unavailable: None,
            },
        );
        assert_eq!(board.projects[0].scan_error, None);
        assert_eq!(
            board.items.len(),
            4,
            "ordinary and both legacy worktrees have cards"
        );
        for branch in ["main", "feature"] {
            let item = board
                .items
                .iter()
                .find(|item| item.branch.as_deref() == Some(branch))
                .unwrap();
            assert_eq!(item.error, None);
            assert_eq!(item.dirty.as_ref().unwrap().paths, 1);
            if branch == "feature" {
                assert_eq!(item.head.as_ref().unwrap().oid, head);
                assert_eq!(item.comparison.as_ref().unwrap().ahead, 1);
            }
        }
        let card_at = |path: &Path| {
            board
                .items
                .iter()
                .find(|item| {
                    item.worktree
                        .as_ref()
                        .is_some_and(|worktree| worktree.path == path)
                })
                .unwrap()
        };
        let raw_card = card_at(&legacy);
        let literal_card = card_at(&literal);
        assert_eq!(raw_card.branch.as_deref(), Some(r"legacy-\xFF"));
        assert_eq!(literal_card.branch.as_deref(), Some(literal_name));
        assert_eq!(raw_card.label(), r"legacy-\xFF");
        assert_eq!(literal_card.label(), literal_name);
        assert_ne!(raw_card.label(), literal_card.label());
        assert_ne!(raw_card.key, literal_card.key);
        assert_eq!(raw_card.head.as_ref().unwrap().oid, legacy_head);
        assert_eq!(literal_card.head.as_ref().unwrap().oid, literal_head);
        assert_eq!(raw_card.comparison.as_ref().unwrap().ahead, 2);
        assert_eq!(literal_card.comparison.as_ref().unwrap().ahead, 3);
        assert_eq!(raw_card.comparison.as_ref().unwrap().behind, 0);
        assert_eq!(literal_card.comparison.as_ref().unwrap().behind, 0);
        assert_eq!(raw_card.dirty.as_ref().unwrap().paths, 1);
        assert_eq!(literal_card.dirty.as_ref().unwrap().paths, 2);
        assert!(raw_card.pull_request.is_none());
        assert_eq!(literal_card.pull_request.as_ref().unwrap().number, 7);
        // Commands resolve the exact identity, and the label the table
        // shows names the same card without aliasing the literal branch.
        for name in [raw_card.key.storage_key(), raw_card.label()] {
            assert_eq!(Handle::card(&board, &name).unwrap().key, raw_card.key);
        }
        assert_eq!(
            Handle::card(&board, literal_name).unwrap().key,
            literal_card.key
        );
        assert_eq!(tracked.local.as_ref().unwrap().branch_names.len(), 4);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn non_utf8_branch_preserves_first_work_cards() {
        non_utf8_branch_work_cards(false);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn non_utf8_branch_preserves_refreshed_work_cards() {
        non_utf8_branch_work_cards(true);
    }

    #[test]
    fn disconnecting_an_unrelated_client_does_not_wake_the_forge() {
        let handle = polling_handle();
        let generation = handle.0.forge.observe();
        handle.unwatch(1);
        assert_eq!(handle.0.forge.observe(), generation);
    }

    #[test]
    fn last_work_watcher_detaching_restores_idle_polling_without_an_extra_read() {
        let handle = polling_handle();
        let first = Arc::new(DeliveryQueue::new(1, 16));
        let second = Arc::new(DeliveryQueue::new(2, 16));
        {
            let mut publication = handle.publication();
            publication.watchers.insert(1, Arc::downgrade(&first));
            publication.watchers.insert(2, Arc::downgrade(&second));
        }
        let last = Instant::now();
        {
            let mut shared = handle.shared();
            let tracked = shared.track(Path::new("/fixture/repo"), "repo", 0, None);
            tracked.last_poll = Some(last);
            tracked.next_poll = last + forge::interval(false, 0);
            shared.set_watching(true);
            assert_eq!(
                shared.projects[Path::new("/fixture/repo")].next_poll,
                last + forge::WATCHED_INTERVAL
            );
        }
        handle.unwatch(1);
        assert!(
            handle.shared().board_being_read(),
            "the other window still reads Work"
        );
        handle.unwatch(2);
        let shared = handle.shared();
        assert!(
            !shared.board_being_read(),
            "UI watches leave no two-minute read lease"
        );
        assert_eq!(
            shared.projects[Path::new("/fixture/repo")].next_poll,
            last + forge::interval(false, 0)
        );
    }

    #[test]
    fn work_watcher_changes_preserve_cli_reads_explicit_refresh_and_backoff() {
        let handle = polling_handle();
        let mut shared = handle.shared();
        let last = Instant::now();
        let tracked = shared.track(Path::new("/fixture/repo"), "repo", 0, None);
        tracked.last_poll = Some(last);
        tracked.failures = 2;
        tracked.poll_requested = true;
        tracked.read_at = Some(last);
        shared.set_watching(true);
        shared.set_watching(false);
        let tracked = &shared.projects[Path::new("/fixture/repo")];
        assert!(
            tracked.being_read(shared.watching),
            "an explicit CLI read retains its own lease"
        );
        assert_eq!(tracked.next_poll, last + forge::interval(true, 2));
        assert!(
            tracked.poll_requested,
            "an explicit fresh request is not lost"
        );
        shared
            .projects
            .get_mut(Path::new("/fixture/repo"))
            .unwrap()
            .read_at = Some(last - READ_WINDOW);
        shared.set_watching(true);
        shared.set_watching(false);
        assert!(!shared.projects[Path::new("/fixture/repo")].being_read(shared.watching));
        assert_eq!(
            shared.projects[Path::new("/fixture/repo")].next_poll,
            last + forge::interval(false, 2)
        );
    }

    /// A watched conversation reads its own project. The others keep the
    /// unwatched cadence, and the board's tickets stay unread.
    #[test]
    fn reading_one_project_leaves_the_others_at_the_unwatched_cadence() {
        let handle = polling_handle();
        let mut shared = handle.shared();
        let last = Instant::now() - forge::WATCHED_INTERVAL;
        for name in ["read", "other"] {
            let tracked = shared.track(&Path::new("/fixture").join(name), name, 0, None);
            tracked.last_poll = Some(last);
            tracked.next_poll = last + forge::interval(false, 0);
        }
        let watching = shared.watching;
        let read = shared.track(Path::new("/fixture/read"), "read", 0, None);
        assert!(read.read(watching), "the first read reschedules the poller");
        assert_eq!(read.next_poll, last + forge::WATCHED_INTERVAL);
        assert!(
            read.poll_requested,
            "a listing gone stale while unread is refreshed"
        );
        assert!(!read.read(watching), "a repeated read changes nothing");
        assert!(!shared.board_being_read());
        let other = &shared.projects[Path::new("/fixture/other")];
        assert!(!other.being_read(shared.watching));
        assert_eq!(other.next_poll, last + forge::interval(false, 0));
        assert!(!other.poll_requested);

        // A window watching the board and leaving keeps each project's own
        // cadence.
        shared.set_watching(true);
        shared.set_watching(false);
        assert_eq!(
            shared.projects[Path::new("/fixture/read")].next_poll,
            last + forge::WATCHED_INTERVAL
        );
        assert_eq!(
            shared.projects[Path::new("/fixture/other")].next_poll,
            last + forge::interval(false, 0)
        );
    }

    /// A scoped board request reads its projects and the tickets; the next
    /// poll of each is due at its own cadence.
    #[test]
    fn a_board_request_reads_only_the_projects_in_its_scope() {
        let handle = polling_handle();
        let mut shared = handle.shared();
        for name in ["read", "other", "local"] {
            let tracked = shared.track(&Path::new("/fixture").join(name), name, 0, None);
            tracked.forge = Forge::Pending;
        }
        shared
            .projects
            .get_mut(Path::new("/fixture/local"))
            .unwrap()
            .forge = Forge::NotGitHub;
        shared.read_board(&[
            test_project("/fixture/read"),
            test_project("/fixture/local"),
        ]);
        assert!(shared.board_being_read());
        let watching = shared.watching;
        let interval = |name: &str| {
            shared.projects[&Path::new("/fixture").join(name)].forge_interval(watching)
        };
        assert_eq!(interval("read"), forge::WATCHED_INTERVAL);
        assert_eq!(interval("other"), forge::interval(false, 0));
        assert_eq!(interval("local"), forge::NOT_GITHUB_INTERVAL);
        // A window watching the board reads every project.
        assert_eq!(
            shared.projects[Path::new("/fixture/other")].forge_interval(true),
            forge::WATCHED_INTERVAL
        );
    }

    /// A read while failing keeps the backoff, only shortened to the watched
    /// one, and asks for no extra poll.
    #[test]
    fn reading_a_failing_project_keeps_its_backoff() {
        let handle = polling_handle();
        let mut shared = handle.shared();
        let last = Instant::now() - forge::WATCHED_INTERVAL;
        let tracked = shared.track(Path::new("/fixture/repo"), "repo", 0, None);
        tracked.last_poll = Some(last);
        tracked.failures = 2;
        tracked.next_poll = last + forge::interval(false, 2);
        assert!(tracked.read(false));
        assert_eq!(tracked.next_poll, last + forge::interval(true, 2));
        assert!(!tracked.poll_requested);
    }

    /// A window that starts watching brings a failing poll forward to one
    /// watched interval after its last attempt, however far its backoff had
    /// grown, but never ahead of a rate limit's reset or a healthy deadline.
    #[test]
    fn a_window_coming_to_look_retries_a_failing_poll_and_leaves_a_rate_limit_to_its_reset() {
        let handle = polling_handle();
        let mut shared = handle.shared();
        let last = Instant::now() - forge::WATCHED_INTERVAL;
        let failing = shared.track(Path::new("/fixture/failing"), "failing", 0, None);
        failing.last_poll = Some(last);
        failing.failures = 6;
        failing.next_poll = last + forge::interval(true, 6);
        let limited = shared.track(Path::new("/fixture/limited"), "limited", 1, None);
        limited.last_poll = Some(last);
        // As `poll_failed` leaves a rate-limited project: no failures, paused.
        limited.failures = 0;
        limited.paused_until = Some(crate::github::polling::now() + 600);
        limited.next_poll = pause_ends(limited.paused_until.unwrap());
        let limited_deadline = limited.next_poll;
        let healthy = shared.track(Path::new("/fixture/healthy"), "healthy", 2, None);
        healthy.last_poll = Some(last);
        healthy.next_poll = last + forge::interval(true, 0);
        let healthy_deadline = healthy.next_poll;
        shared.retry_failed_polls();
        let project = |path: &str| &shared.projects[Path::new(path)];
        assert_eq!(
            project("/fixture/failing").next_poll,
            last + forge::WATCHED_INTERVAL
        );
        assert_eq!(
            project("/fixture/failing").failures,
            6,
            "the backoff resumes if it fails again"
        );
        assert!(!project("/fixture/failing").poll_requested);
        assert_eq!(project("/fixture/limited").next_poll, limited_deadline);
        assert_eq!(project("/fixture/healthy").next_poll, healthy_deadline);
    }

    fn rate_limited(reset_in: Duration) -> forge::Outcome {
        forge::Outcome::Failed(forge::Failure {
            message: "GitHub rate limit reached. Retrying at 18:42 UTC".into(),
            retry_at: Some(crate::github::polling::now() + reset_in.as_secs()),
        })
    }

    #[test]
    fn a_listing_that_reads_again_ends_the_lookups_outage() {
        let synced = |error: Option<&str>| Forge::Synced {
            at_unix_ms: 1_000,
            error: error.map(str::to_owned),
        };
        let unavailable = Forge::Unavailable {
            reason: "gh: failed".into(),
        };
        assert!(listing_recovered(
            &synced(Some("gh: failed")),
            &synced(None)
        ));
        assert!(listing_recovered(&unavailable, &synced(None)));
        assert!(!listing_recovered(&synced(None), &synced(None)));
        assert!(!listing_recovered(&Forge::Pending, &synced(None)));
        assert!(!listing_recovered(
            &unavailable,
            &synced(Some("gh: failed"))
        ));
    }

    /// A rate limit pauses a project until it resets, however it is read or
    /// watched meanwhile, and then polls at its usual cadence, not after an
    /// outage's doubling backoff, earlier outages included.
    #[test]
    fn a_rate_limited_project_polls_again_when_the_limit_resets() {
        let handle = polling_handle();
        let mut shared = handle.shared();
        let tracked = shared.track(Path::new("/fixture/repo"), "repo", 0, None);
        tracked.failures = 3;
        let polled = Instant::now();
        tracked.last_poll = Some(polled);
        let reset_in = Duration::from_secs(20 * 60);
        tracked.polled(rate_limited(reset_in), 1_000, true);
        assert_eq!(tracked.failures, 0, "a rate limit is not an outage");
        assert!(tracked.paused());
        let reset = tracked.next_poll;
        let early = Duration::from_secs(5);
        assert!(reset >= polled + reset_in && reset <= Instant::now() + reset_in + early);
        assert!(!tracked.forge_due(Instant::now()));

        // Reading it neither brings the poll forward nor asks for one, nor
        // does a window arriving or leaving, beyond the second the wall
        // clock may tick meanwhile.
        let near = |at: Instant| at.max(reset) - at.min(reset) <= Duration::from_secs(1);
        tracked.read_at = Some(polled - READ_WINDOW);
        tracked.last_poll = Some(polled - forge::WATCHED_INTERVAL);
        tracked.read(false);
        assert!(near(tracked.next_poll));
        assert!(!tracked.poll_requested);
        shared.set_watching(true);
        assert!(near(shared.projects[Path::new("/fixture/repo")].next_poll));
        shared.set_watching(false);
        assert!(near(shared.projects[Path::new("/fixture/repo")].next_poll));

        // A reset passed by the wall clock is due, though a suspend kept
        // the monotonic deadline from arriving.
        let tracked = shared.projects.get_mut(Path::new("/fixture/repo")).unwrap();
        tracked.paused_until = Some(crate::github::polling::now());
        assert!(tracked.forge_due(Instant::now()));

        // An outage still backs off, and clears the pause.
        tracked.polled(
            forge::Outcome::Failed(forge::Failure::from("network unreachable".to_owned())),
            1_000,
            true,
        );
        assert_eq!(tracked.failures, 1);
        assert!(tracked.paused_until.is_none());
        assert_eq!(
            tracked.forge,
            Forge::Unavailable {
                reason: "network unreachable".into()
            }
        );
        // So does a reset about now, which means the clocks disagree.
        tracked.polled(rate_limited(Duration::from_secs(1)), 1_000, true);
        assert_eq!(tracked.failures, 2);
        assert!(!tracked.paused());
    }

    /// A board read during a pause doesn't ask for a poll the limit would
    /// refuse; once the limit resets, one does.
    #[test]
    fn a_board_read_during_a_rate_limit_waits_for_the_reset() {
        let handle = polling_handle();
        let selected = [test_project("/fixture/repo")];
        {
            let mut shared = handle.shared();
            let tracked = shared.track(&selected[0].repository, &selected[0].name, 0, None);
            tracked.local = Some(Arc::new(scan::Local::default()));
            tracked.pending = None;
            tracked.polled(rate_limited(Duration::from_secs(600)), 1_000, false);
            tracked.last_poll = Some(Instant::now() - forge::WATCHED_INTERVAL);
        }
        handle.settle(&selected, false, handle.shared());
        assert!(!handle.shared().projects[&selected[0].repository].poll_requested);

        handle
            .shared()
            .projects
            .get_mut(&selected[0].repository)
            .unwrap()
            .paused_until = Some(crate::github::polling::now());
        handle.settle(&selected, false, handle.shared());
        assert!(handle.shared().projects[&selected[0].repository].poll_requested);
    }

    #[test]
    fn work_watcher_reconnect_preserves_failed_backoff_but_refreshes_healthy_stale_data() {
        let handle = polling_handle();
        let selected = [test_project("/fixture/repo")];
        let deadline = {
            let mut shared = handle.shared();
            let tracked = shared.track(&selected[0].repository, &selected[0].name, 0, None);
            tracked.local = Some(Arc::new(scan::Local::default()));
            tracked.pending = None;
            tracked.last_poll = Some(Instant::now() - forge::WATCHED_INTERVAL);
            tracked.failures = 2;
            tracked.forge = Forge::Unavailable {
                reason: "temporarily unavailable".into(),
            };
            tracked.next_poll = Instant::now() + forge::interval(true, tracked.failures);
            tracked.next_poll
        };
        // watch() settles the initial board before registering its watch.
        // Settling and `set_watching` alone keep the backoff; `watch()` then
        // brings it forward in `retry_failed_polls`, tested separately.
        handle.settle(&selected, false, handle.shared());
        {
            let mut shared = handle.shared();
            shared.set_watching(true);
            let tracked = &shared.projects[&selected[0].repository];
            assert!(!tracked.poll_requested);
            assert_eq!(tracked.next_poll, deadline);
        }
        handle
            .shared()
            .projects
            .get_mut(&selected[0].repository)
            .unwrap()
            .failures = 0;
        handle.settle(&selected, false, handle.shared());
        assert!(handle.shared().projects[&selected[0].repository].poll_requested);
    }

    #[test]
    fn signals_keep_a_notification_sent_before_the_wait() {
        let signal = Signal::default();
        let observed = signal.observe().unwrap();
        signal.notify();
        let started = Instant::now();
        signal.wait(observed, Duration::from_secs(10));
        assert!(started.elapsed() < Duration::from_secs(5));
        signal.stop();
        assert_eq!(signal.observe(), None);
    }

    #[test]
    fn watchers_keep_only_the_latest_pending_board_revision() {
        let host = super::super::service::test_host();
        let board = |generated_at_unix_ms, stale_after_days| Board {
            generated_at_unix_ms,
            stale_after_days,
            projects: Vec::new(),
            items: Vec::new(),
            linear_unavailable: None,
        };
        // Everything a queue was sent; `pop` blocks while one is open.
        let received = |delivery: &DeliveryQueue| {
            delivery.close_after_drain();
            std::iter::from_fn(|| delivery.pop())
                .map(|outbound| match outbound.into_message() {
                    ServerMessage::WorkBoard { revision, board } => {
                        (revision, board.stale_after_days)
                    }
                    message => panic!("unexpected {message:?}"),
                })
                .collect::<Vec<_>>()
        };
        let first = Arc::new(DeliveryQueue::new(1, 16));
        let second = Arc::new(DeliveryQueue::new(2, 16));
        let gone = Arc::new(DeliveryQueue::new(3, 16));
        let mut publication = Publication::default();
        publication.watchers.insert(1, Arc::downgrade(&first));
        publication.watchers.insert(2, Arc::downgrade(&second));
        publication.watchers.insert(3, Arc::downgrade(&gone));
        drop(gone);

        publication.offer(&host, &board(1, 7), None);
        assert!(!publication.watchers.contains_key(&3));
        // Only the clock moved: nothing to send.
        publication.offer(&host, &board(2, 7), None);
        // A subscriber's own board is its answer, not a push.
        publication.offer(&host, &board(3, 14), Some(1));
        assert_eq!(publication.revision, 2);
        assert_eq!(received(&first), [(1, 7)]);
        assert_eq!(received(&second), [(2, 14)]);
    }

    #[test]
    fn opposite_pin_writes_publish_a_new_revision_even_when_the_board_is_unchanged() {
        let host = super::super::service::test_host();
        let handle = polling_handle();
        let directory = tempfile::tempdir().unwrap();
        *handle.0.store.lock().unwrap() =
            Some(store::Store::open(&directory.path().join("work.sqlite3")).unwrap());
        let selected = [test_project("/repo")];
        let now = Instant::now();
        track_polled(
            &mut handle.shared(),
            vec![polled_worktree("/repo/feature", now, None)],
            now,
        );
        let assemble = || {
            let mut board = handle.assemble(&host, &selected);
            board.generated_at_unix_ms = 0;
            board
        };
        let original = assemble();
        let item = &original.items[0];
        assert!(!item.pinned);
        handle.publication().offer(&host, &original, None);

        let first = Arc::new(DeliveryQueue::new(1, 16));
        let second = Arc::new(DeliveryQueue::new(2, 16));
        {
            let mut publication = handle.publication();
            publication.watchers.insert(1, Arc::downgrade(&first));
            publication.watchers.insert(2, Arc::downgrade(&second));
        }
        let pin = |column| {
            handle
                .save_pin(item.clone(), column, original.stale_after_days)
                .unwrap()
                .1
        };
        assert_eq!(pin(Some(Column::InReview)), 1);
        assert_eq!(pin(None), 1);

        let final_board = assemble();
        assert_eq!(final_board, original);
        {
            let mut publication = handle.publication();
            publication.offer(&host, &final_board, None);
            publication.offer(&host, &final_board, None);
            assert_eq!(publication.revision, 2);
        }
        for delivery in [first, second] {
            delivery.close_after_drain();
            assert!(matches!(
                delivery.pop().unwrap().into_message(),
                ServerMessage::WorkBoard { revision: 2, board } if *board == original
            ));
            assert!(delivery.pop().is_none());
        }
    }

    #[test]
    fn pins_outlive_their_card_only_until_git_and_the_forge_disagree() {
        let mut tracked = Tracked::new("repo".into(), 0, forge::Listings::default());
        assert!(tracked.live_pin("branch:gone"), "nothing is known yet");
        let mut local = scan::Local::default();
        local.worktrees.push(scan::Worktree {
            id: WorktreeId::new(),
            path: "/repo".into(),
            primary: true,
            locked: false,
            created_at_unix_ms: None,
            branch: Some("checked-out".into()),
            head: None,
            comparison: None,
            dirty: None,
            link: None,
            error: None,
            status_read_at: None,
        });
        // A branch between worktrees keeps its pin until its pull request
        // finishes.
        local
            .branch_names
            .extend(["checked-out", "open", "draft", "merged", "switched-away"].map(String::from));
        tracked.local = Some(Arc::new(local));
        let pull_request = |branch: &str, state: &str, draft: bool| {
            serde_json::from_value(serde_json::json!({
                "number": 1,
                "title": branch,
                "state": state,
                "isDraft": draft,
                "headRefName": branch,
                "headRefOid": "oid",
                "baseRefName": "main",
                "updatedAt": "2026-10-01T00:00:00Z",
                "url": "https://github.com/me/repo/pull/1",
            }))
            .unwrap()
        };
        tracked.snapshot = Some(Arc::new(forge::Snapshot {
            repository: crate::github::GitHubRepoKey::new("github.com", None, "me", "repo")
                .unwrap(),
            remotes: Vec::new(),
            pull_requests: vec![
                pull_request("open", "OPEN", false),
                pull_request("draft", "CLOSED", true),
                pull_request("merged", "MERGED", false),
            ],
            others: BTreeMap::new(),
            read: None,
            others_read: BTreeMap::new(),
        }));
        assert!(tracked.live_pin("branch:checked-out"));
        assert!(tracked.live_pin("branch:open"));
        assert!(tracked.live_pin("branch:draft"));
        assert!(!tracked.live_pin("branch:merged"));
        assert!(tracked.live_pin("branch:switched-away"));
        assert!(!tracked.live_pin("branch:gone"));
        assert!(tracked.live_pin("worktree:/repo"));
        assert!(!tracked.live_pin("worktree:/repo/.worktrees/gone"));
        assert!(tracked.live_pin("unknown-layout"));
    }

    fn polled_worktree(path: &str, read: Instant, modified: Option<u64>) -> scan::Worktree {
        scan::Worktree {
            id: WorktreeId::new(),
            path: path.into(),
            primary: false,
            locked: false,
            created_at_unix_ms: None,
            branch: None,
            head: None,
            comparison: None,
            dirty: Some(crate::work::Dirty {
                paths: u32::from(modified.is_some()),
                conflicted: 0,
                newest_modified_at_unix_ms: modified,
            }),
            link: None,
            error: None,
            status_read_at: Some(read),
        }
    }

    fn track_polled(
        shared: &mut Shared,
        worktrees: Vec<scan::Worktree>,
        last_scan: Instant,
    ) -> &mut Tracked {
        let mut local = scan::Local::default();
        local.worktrees = worktrees;
        let tracked = shared.track(Path::new("/repo"), "repo", 0, None);
        tracked.local = Some(Arc::new(local));
        tracked.last_scan = Some(last_scan);
        tracked.pending = None;
        tracked
    }

    #[test]
    fn a_project_whose_bookkeeping_is_not_watched_polls_only_its_due_worktrees() {
        let handle = polling_handle();
        let mut shared = handle.shared();
        let start = Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        // One checkout was edited an hour ago, one is being edited now,
        // another has a live session, and the rest of a large project sits
        // untouched, most of it read more recently. An hour-old edit still
        // places the card in Active, but only a live session or a fresh edit
        // earns the short fallback polling cadence.
        let edited = polled_worktree(
            "/repo/.worktrees/edited",
            start,
            Some(now_unix_ms() - 60 * 60 * 1000),
        );
        let editing = polled_worktree("/repo/.worktrees/editing", start, Some(now_unix_ms()));
        let session = polled_worktree("/repo/.worktrees/session", start, None);
        let nearly_due = polled_worktree("/repo/.worktrees/nearly-due", start, None);
        let quiet = (0..300)
            .map(|index| polled_worktree(&format!("/repo/.worktrees/quiet-{index}"), at(94), None))
            .collect::<Vec<_>>();
        shared
            .session_activity
            .insert(session.path.clone(), now_unix_ms());
        let worktrees = [
            edited.clone(),
            editing.clone(),
            session.clone(),
            nearly_due.clone(),
        ]
        .into_iter()
        .chain(quiet)
        .collect();
        track_polled(&mut shared, worktrees, at(94));
        let tracked = &shared.projects[Path::new("/repo")];

        assert_eq!(
            shared.next_poll(tracked),
            Some(at(15)),
            "the next poll is the earliest worktree's"
        );
        let due = |now| {
            shared
                .due_polls(tracked, now)
                .map(|change| change.worktrees)
        };
        assert_eq!(due(at(14)), None);
        assert_eq!(
            due(at(15)),
            Some(BTreeSet::from([editing.id, session.id])),
            "an hour-old edit does not earn the short polling cadence"
        );
        assert_eq!(
            due(at(110)),
            Some(BTreeSet::from([
                edited.id,
                editing.id,
                session.id,
                nearly_due.id
            ])),
            "idle worktrees due in the next active interval join one scan"
        );
        assert!(!shared.due_polls(tracked, at(110)).unwrap().topology);
        // The quiet worktrees still come due at the idle cadence, with the
        // worktree list.
        let idle = shared.due_polls(tracked, at(94) + IDLE_POLL).unwrap();
        assert_eq!(idle.worktrees.len(), 304);
        assert!(idle.topology);
    }

    #[test]
    fn a_project_whose_bookkeeping_is_watched_polls_nothing_while_idle() {
        let handle = polling_handle();
        let mut shared = handle.shared();
        let start = Instant::now();
        // Hundreds of worktrees, every one watched for Git's bookkeeping
        // alone, some dirty from edits long finished.
        let worktrees = (0..800)
            .map(|index| {
                let modified = (index % 10 == 0).then(|| now_unix_ms() - 24 * 60 * 60 * 1000);
                polled_worktree(&format!("/repo/.worktrees/w{index}"), start, modified)
            })
            .collect::<Vec<_>>();
        let unwatched = worktrees.iter().map(|worktree| worktree.id).collect();
        track_polled(&mut shared, worktrees, start).unwatched = Some(unwatched);
        let tracked = &shared.projects[Path::new("/repo")];
        assert_eq!(shared.next_poll(tracked), None, "no Git on a timer");
        assert_eq!(shared.until_scan(start), None);
        shared.queue_polls(start + Duration::from_secs(24 * 60 * 60));
        assert!(shared.projects[Path::new("/repo")].pending.is_none());
    }

    #[test]
    fn an_unwatched_worktree_polls_only_while_something_may_change_it() {
        let handle = polling_handle();
        let mut shared = handle.shared();
        let start = Instant::now();
        let session = polled_worktree("/repo/session", start, None);
        let editing = polled_worktree("/repo/editing", start, Some(now_unix_ms()));
        // Its files are watched, so its edits arrive as events.
        let watched = polled_worktree("/repo/watched", start, Some(now_unix_ms()));
        let quiet = polled_worktree("/repo/quiet", start, None);
        shared
            .session_activity
            .insert(session.path.clone(), now_unix_ms());
        let unwatched = BTreeSet::from([session.id, editing.id, quiet.id]);
        track_polled(
            &mut shared,
            vec![session.clone(), editing.clone(), watched, quiet],
            start,
        )
        .unwatched = Some(unwatched);
        let tracked = &shared.projects[Path::new("/repo")];
        assert_eq!(shared.next_poll(tracked), Some(start + ACTIVE_POLL));
        let due = shared.due_polls(tracked, start + ACTIVE_POLL).unwrap();
        assert_eq!(due.worktrees, BTreeSet::from([session.id, editing.id]));
        assert!(!due.topology, "the watcher reports the worktree list");
    }

    #[test]
    fn a_window_watching_the_board_reads_long_unread_worktrees_once() {
        let handle = polling_handle();
        let mut shared = handle.shared();
        let start = Instant::now();
        let long_unread = polled_worktree("/repo/long-unread", start, None);
        let recent = polled_worktree("/repo/recent", start + SHOWN_STALE, None);
        let watched = polled_worktree("/repo/watched", start, None);
        let unwatched = BTreeSet::from([long_unread.id, recent.id]);
        track_polled(
            &mut shared,
            vec![long_unread.clone(), recent, watched],
            start + SHOWN_STALE,
        )
        .unwatched = Some(unwatched);
        assert!(shared.read_stale(start + SHOWN_STALE));
        assert_eq!(
            shared.projects[Path::new("/repo")]
                .pending
                .as_ref()
                .map(|change| change.worktrees.clone()),
            Some(BTreeSet::from([long_unread.id]))
        );
    }

    #[test]
    fn watched_edits_do_not_postpone_an_unwatched_worktrees_poll() {
        let handle = polling_handle();
        let mut shared = handle.shared();
        let start = Instant::now();
        let watched = polled_worktree("/repo/watched", start, Some(now_unix_ms()));
        let unwatched = polled_worktree("/repo/unwatched", start, None);
        track_polled(&mut shared, vec![watched.clone(), unwatched.clone()], start).covered = false;

        for k in 1..=(IDLE_POLL.as_secs() / SCAN_SPACING.as_secs()) {
            let published = start + SCAN_SPACING * u32::try_from(k).unwrap();
            let tracked = shared.projects.get_mut(Path::new("/repo")).unwrap();
            tracked.last_scan = Some(published);
            let mut local = (**tracked.local.as_ref().unwrap()).clone();
            local
                .worktrees
                .iter_mut()
                .find(|worktree| worktree.id == watched.id)
                .unwrap()
                .status_read_at = Some(published);
            tracked.local = Some(Arc::new(local));

            let tracked = &shared.projects[Path::new("/repo")];
            assert!(
                shared
                    .due_polls(tracked, start + IDLE_POLL)
                    .unwrap()
                    .worktrees
                    .contains(&unwatched.id),
                "selective publish {k} must retain the unwatched worktree's deadline"
            );
            assert!(shared.next_poll(tracked) <= Some(start + IDLE_POLL));
        }
    }

    #[test]
    fn a_scanning_project_queues_its_polls_only_after_the_scan_publishes() {
        let handle = polling_handle();
        let mut shared = handle.shared();
        let start = Instant::now();
        let edited = polled_worktree("/repo/edited", start, Some(now_unix_ms()));
        let quiet = polled_worktree("/repo/quiet", start, None);
        shared
            .session_activity
            .insert(edited.path.clone(), now_unix_ms());
        track_polled(&mut shared, vec![edited.clone(), quiet], start).scanning = true;
        let due = start + ACTIVE_POLL;

        // The facts predate the running scan, which may be reading the same
        // worktrees: queuing them now would read them again after it.
        shared.queue_polls(due);
        assert!(shared.projects[Path::new("/repo")].pending.is_none());
        assert_eq!(
            shared.until_scan(due),
            None,
            "its worker wakes the scanner when it is done"
        );

        let tracked = shared.projects.get_mut(Path::new("/repo")).unwrap();
        tracked.scanning = false;
        shared.queue_polls(due);
        assert_eq!(
            shared.projects[Path::new("/repo")]
                .pending
                .as_ref()
                .map(|change| change.worktrees.clone()),
            Some(BTreeSet::from([edited.id]))
        );
    }

    #[test]
    fn a_pending_scan_waits_for_its_spacing_rather_than_the_poll() {
        let handle = polling_handle();
        let mut shared = handle.shared();
        let start = Instant::now();
        let edited = polled_worktree("/repo/edited", start, Some(now_unix_ms()));
        shared
            .session_activity
            .insert(edited.path.clone(), now_unix_ms());
        track_polled(&mut shared, vec![edited], start);
        assert_eq!(shared.until_scan(start), Some(ACTIVE_POLL));

        // A poll already queued but held by the spacing must not keep the
        // scanner waking for the overdue poll that queued it.
        let late = start + ACTIVE_POLL + Duration::from_secs(1);
        shared.queue_polls(late);
        let tracked = shared.projects.get_mut(Path::new("/repo")).unwrap();
        tracked.last_scan = Some(start + ACTIVE_POLL);
        assert_eq!(
            shared.until_scan(late),
            Some(SCAN_SPACING - Duration::from_secs(1))
        );
    }
    #[test]
    fn duplicate_invalid_branch_pins_follow_the_exact_checkout() {
        let handle = polling_handle();
        let mut shared = handle.shared();
        let tracked = shared.track(Path::new("/repo/.git"), "repo", 0, None);
        let identity = ":6c65676163792dff";
        let worktree = polled_worktree("/repo/legacy", Instant::now(), None);
        let key = format!("branch:{identity}:{}", worktree.id);
        let mut local = scan::Local::default();
        local.worktrees.push(worktree);
        local.worktrees[0].branch = Some(identity.into());
        tracked.local = Some(Arc::new(local));
        assert!(tracked.live_pin(&key));
        Arc::make_mut(tracked.local.as_mut().unwrap()).worktrees[0].branch =
            Some("legacy-\u{fffd}".into());
        assert!(!tracked.live_pin(&key));
    }
}
