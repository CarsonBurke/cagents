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
//! be watched at all is polled. What Git said of each worktree is written down,
//! so that the next daemon's first scan reads only those that changed since.
//!
//! A separate forge thread polls GitHub with bounded `gh` calls, so a slow
//! forge delays no local scan. Requests assemble a board from the latest facts
//! without spawning a process unless they ask for a fresh one. A publisher
//! thread sends windows that watch the board each changed board as soon as a
//! scan, poll, pin or session changes it. One more thread measures how much
//! each branch would land, which a board doesn't wait for, and another reads
//! what each session's conversation did to pull requests and branches, so a
//! card can say who holds it. Where the person handed the work over, one more
//! tells that session's agent of conflicts, failed checks and reviews that ask
//! for changes.
mod board;
mod census;
mod conversations;
#[cfg(target_os = "linux")]
mod dead_locks;
pub(in crate::host) mod finished;
mod forge;
mod holders;
mod items;
pub(in crate::host) mod merged_notices;
mod merges;
mod own;
pub(in crate::host) mod removal;
mod scan;
mod send_back;
mod sizes;
mod store;
mod tickets;
mod ties;
mod transcript;

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque},
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex, MutexGuard, OnceLock, Weak,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

use super::{
    agent_execution,
    delivery::DeliveryQueue,
    file_revision::FileRevision,
    state::{ClientId, HostLock, SharedHost},
};
use crate::{
    git_watch,
    model::{ProjectId, ProjectKind, WorktreeId},
    repository::CancellationToken,
    terminal_ipc::ServerMessage,
    work::{Board, Column, Dirty, Forge, Item, Request, Response, Scope},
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
/// Someone who comes to look at the board, as a window comes into view or
/// regains focus, has worktrees whose files are not watched read again, so
/// what they look at is current without a rescan they ask for. One is stale
/// once its status is older than this fraction of the time since anything
/// happened there, as an HTTP cache judges a page that names no lifetime
/// (RFC 9111, 4.2.2): the longer nothing has, the less likely it just did. A
/// status visits every file, and a project can keep a thousand checkouts
/// nobody has touched in weeks. What Git writes in one arrives as an event
/// whatever its age, and so do edits once a session runs there, within the
/// watch budget.
const STALE_FRACTION: u32 = 20;
/// The youngest status read again for someone who looks. A project whose
/// bookkeeping cannot be watched reads every worktree at this cadence all the
/// time.
const STALE_SOONEST: Duration = IDLE_POLL;
/// However quiet its worktree, a status older than this is read again.
const STALE_LATEST: Duration = Duration::from_secs(12 * 60 * 60);
/// How many stale worktrees one scan reads. A scan shows what it read, and
/// starts on what changed meanwhile, only once it is done.
const STALE_READS: usize = 32;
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
/// How often the statuses read since are written down. An update ends a daemon
/// before it has written the last of them. The older ones still have the next
/// daemon read those worktrees again, unless one that was clean was edited,
/// which is why that is written down [at once](Shared::edited).
const STATUS_STAMP: Duration = Duration::from_secs(60);
/// How often a project's listing is written down, a megabyte or more for a
/// busy repository, for what changes in it at nearly every poll: when it was
/// read, and how checks and reviews stand. The next daemon shows those until
/// its first poll. Which pull requests there are, and their states, it also
/// acts on, so a change of those is written down
/// [at once](forge::Snapshot::same_pull_requests).
const LISTING_STAMP: Duration = Duration::from_secs(10 * 60);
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
/// How often watchers are sent a board that says nothing new, only that its
/// facts were read again. A window shows a pull request's state for at least
/// 20 minutes after the read that confirmed it, so it needs these far less
/// often than each poll makes one.
const CONFIRMED_AGAIN: Duration = Duration::from_secs(2 * 60);
/// A watched board whose open projects could not be read tries again after
/// this long.
const REPUBLISH_RETRY: Duration = Duration::from_secs(5);
/// The longest the publisher sleeps: unwatched, it waits for a watcher's
/// notification, and watched, for a change, the clock to move a card or a
/// size to be tried again.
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

    /// Waits until `at`, whatever is notified meanwhile, or until stopped.
    fn pause_until(&self, at: Instant) {
        while let Some(observed) = self.observe()
            && let Some(left) = at.checked_duration_since(Instant::now())
            && !left.is_zero()
        {
            self.wait(observed, left);
        }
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
    /// Whether this daemon has not scanned the project yet.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    first: bool,
    previous: Option<Arc<scan::Local>>,
    change: git_watch::Change,
    full: bool,
    in_use: Arc<BTreeSet<PathBuf>>,
    hints: Arc<scan::ForgeHints>,
    sequence: u64,
}

struct JobsState<T> {
    queue: VecDeque<T>,
    stopped: bool,
}

/// What waits for a worker, such as scans.
struct Jobs<T> {
    state: Mutex<JobsState<T>>,
    ready: Condvar,
}

impl<T> Default for Jobs<T> {
    fn default() -> Self {
        Self {
            state: Mutex::new(JobsState {
                queue: VecDeque::new(),
                stopped: false,
            }),
            ready: Condvar::new(),
        }
    }
}

impl<T> Jobs<T> {
    fn state(&self) -> MutexGuard<'_, JobsState<T>> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn push(&self, jobs: Vec<T>) {
        if jobs.is_empty() {
            return;
        }
        self.state().queue.extend(jobs);
        self.ready.notify_all();
    }

    /// Makes `jobs` all that waits, next to those `kept`, which come after.
    fn replace(&self, jobs: Vec<T>, kept: impl FnMut(&T) -> bool) {
        let mut state = self.state();
        state.queue.retain(kept);
        let others = std::mem::replace(&mut state.queue, jobs.into());
        state.queue.extend(others);
        drop(state);
        self.ready.notify_all();
    }

    /// The next job, if one waits.
    fn pop(&self) -> Option<T> {
        self.state().queue.pop_front()
    }

    fn stop(&self) {
        self.state().stopped = true;
        self.ready.notify_all();
    }

    /// The next job, waiting for one; `None` once stopped.
    fn next(&self) -> Option<T> {
        let state = self.state();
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

/// What the merged-worktree notice watcher reads from the Work board:
/// which projects are open, which have finished both local and forge reads,
/// and which non-primary unlocked worktrees sit at their merged PR's commit.
struct MergedWorktreeScan {
    projects_loaded: bool,
    open_projects: BTreeSet<PathBuf>,
    scanned_projects: BTreeSet<PathBuf>,
    candidates: Vec<merges::Candidate>,
}

/// One open Git project as the board sees it.
struct Tracked {
    id: ProjectId,
    /// The registry assigns a new ordinal even when a project reopens at the same path.
    ordinal: u32,
    name: String,
    local: Option<Arc<scan::Local>>,
    /// The statuses an earlier daemon read, until the first scan has compared
    /// them with the checkouts.
    kept: Option<Arc<scan::Local>>,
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
    /// When someone last came to look at the board, by the [steady
    /// clock](steady_now), until every worktree that was stale then has been
    /// read.
    looked_at: Option<Duration>,
    /// When a scan that re-read every worktree last finished. Most scans
    /// read only what an event moved, so a recent one is not a fresh board.
    last_full_scan: Option<Instant>,
    /// The latest scan sequence invalidated by a fetch: a full scan whose
    /// sequence is at most this started before the fetch and must not mark
    /// `last_full_scan` fresh.
    fetched_at_scan: u64,
    /// Whether the watcher has reported on this project yet.
    registered: bool,
    /// Whether the watcher covers everything this project asked it to.
    covered: bool,
    /// With Git's bookkeeping watched, the worktrees whose own files are
    /// not: an edit there shows only at their next read. `None` while the
    /// bookkeeping is not known to be watched, so the project is polled.
    unwatched: Option<BTreeSet<WorktreeId>>,
    /// When the bookkeeping last stopped being watched. Nothing Git wrote
    /// before then went unseen, so a status read earlier can have missed only
    /// edits to files that aren't watched.
    watched_until: Option<Instant>,
    /// Uncovered only because native registration failed, so registering
    /// the same plan again may restore coverage.
    watch_recoverable: bool,
    /// The latest scan that followed a tracked directory coming into place,
    /// which only a registration after it is sure to watch.
    directories_scan: u64,
    hints: Arc<scan::ForgeHints>,
    forge: Forge,
    snapshot: Option<Arc<forge::Snapshot>>,
    /// The listing changed since it was last written down.
    forge_snapshot_dirty: bool,
    last_forge_snapshot_write: Option<Instant>,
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

fn listing_json(snapshot: &forge::Snapshot) -> Option<String> {
    serde_json::to_string(snapshot)
        .inspect_err(
            |error| tracing::warn!(%error, "the Work board forge snapshot could not be serialized"),
        )
        .ok()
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
            kept: None,
            scan_error: None,
            scans_started: 0,
            scans: 0,
            scanning: false,
            pending: Some(full_change()),
            full: true,
            urgent: false,
            last_scan: None,
            looked_at: None,
            last_full_scan: None,
            fetched_at_scan: 0,
            registered: false,
            covered: false,
            unwatched: None,
            watched_until: None,
            watch_recoverable: false,
            directories_scan: 0,
            hints: Arc::default(),
            forge: Forge::Pending,
            snapshot: None,
            forge_snapshot_dirty: false,
            last_forge_snapshot_write: None,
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

    /// Whether edits to `worktree`'s files may go unseen. While a checkout
    /// can't be planned the project keeps its last plan, and nothing watches a
    /// worktree that came or moved since.
    fn files_unwatched(&self, worktree: &scan::Worktree) -> bool {
        self.unwatched
            .as_ref()
            .is_none_or(|unwatched| unwatched.contains(&worktree.id))
            || self.local.as_ref().is_some_and(|local| {
                local.plan_error.is_some()
                    && !local
                        .plan
                        .iter()
                        .flat_map(|plan| &plan.worktrees)
                        .any(|planned| planned.id == worktree.id && planned.root == worktree.path)
            })
    }

    /// Until when nothing Git wrote after `read` can have gone unseen.
    fn seen_until(&self, read: Instant) -> Instant {
        self.watched_until.map_or(read, |until| read.max(until))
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
            // After a lot of new branches, a few polls close together say
            // what merged, rather than one batch every ten minutes.
            let soon = self.being_read(watching) || self.memory.catching_up();
            forge::interval(soon, self.failures)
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

    /// Takes over what an earlier daemon wrote down.
    fn restore(&mut self, restored: Restored) {
        if let Some((at, snapshot)) = restored.forge {
            self.restore_snapshot(at, snapshot);
        }
        if !restored.statuses.is_empty() {
            self.kept = Some(Arc::new(scan::Local::kept(restored.statuses)));
            // So the first scan need not read every worktree.
            self.full = false;
        }
    }

    /// What the next scan starts from, and what may have changed since.
    fn begin_scan(&mut self) -> (Option<Arc<scan::Local>>, git_watch::Change) {
        let mut change = self.pending.take().unwrap_or_default();
        if self.local.is_none() && self.kept.is_some() {
            // Any of it may have changed while no daemon ran.
            change.rescan = true;
            return (self.kept.clone(), change);
        }
        (self.local.clone(), change)
    }

    fn restore_snapshot(&mut self, synced_at_unix_ms: u64, snapshot: forge::Snapshot) {
        self.memory.seed_from_snapshot(&snapshot);
        self.memory.restore_merged(&snapshot);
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
                // One of several pull requests from branches of one name,
                // whose names can't have a colon.
                if let Some((name, number)) = branch.split_once(':')
                    && !name.is_empty()
                {
                    return self.snapshot.as_ref().is_none_or(|snapshot| {
                        snapshot.pull_requests.iter().any(|listed| {
                            listed.number.to_string() == number && listed.state.0 == "OPEN"
                        })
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

/// What earlier daemons wrote down of one project.
#[derive(Default)]
struct Restored {
    /// GitHub's listing, and when it was read.
    forge: Option<(u64, forge::Snapshot)>,
    statuses: Vec<store::Status>,
}

struct Shared {
    projects: BTreeMap<PathBuf, Tracked>,
    /// True once `refresh_projects` has loaded the open project list at least once.
    projects_loaded: bool,
    /// GitHub facts shared by every local project that names the same remote.
    listings: forge::Listings,
    pins: Arc<BTreeMap<(PathBuf, String), Column>>,
    session_activity: Arc<HashMap<PathBuf, u64>>,
    /// How much the branches measured so far would land.
    sizes: Arc<sizes::Sizes>,
    /// Worktrees a live session runs in now, whose files are watched first.
    in_use: Arc<BTreeSet<PathBuf>>,
    /// A worktree that was clean no longer is, and the statuses haven't been
    /// written down since.
    edited: bool,
    /// Resolved Linear tickets by reference: a linked issue's id or a branch
    /// name's identifier.
    tickets: Arc<BTreeMap<String, store::Ticket>>,
    /// Why Linear cannot be asked about tickets cards still want.
    linear_unavailable: Option<String>,
    /// A person refreshed the board, so tickets that couldn't be read are
    /// tried again.
    refresh_tickets: bool,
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
        restored: Option<Restored>,
    ) -> &mut Tracked {
        use std::collections::btree_map::Entry;

        let create = || {
            let mut tracked = Tracked::new(name.to_owned(), ordinal, self.listings.clone());
            if let Some(restored) = restored {
                tracked.restore(restored);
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
            if !watching {
                tracked.looked_at = None;
            }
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
    ///
    /// Those rare reads count from when the bookkeeping stopped being watched.
    /// It counts as unwatched from any watched directory going away, as one
    /// does when a worktree is removed or a rebase ends, to the registration
    /// that follows in seconds. Reading every checkout for that would find
    /// only edits to files nothing watches, which otherwise wait until someone
    /// looks at the board.
    fn next_poll(&self, tracked: &Tracked) -> Option<Instant> {
        let last = tracked.last_scan?;
        let worktrees = tracked.local.iter().flat_map(|local| &local.worktrees);
        match &tracked.unwatched {
            Some(_) => worktrees
                .filter(|worktree| {
                    tracked.files_unwatched(worktree) && self.worktree_live(worktree)
                })
                .map(|worktree| worktree.status_read_at.unwrap_or(last) + ACTIVE_POLL)
                .min(),
            None => std::iter::once(Self::list_due(tracked, last))
                .chain(worktrees.map(|worktree| self.worktree_due(tracked, worktree, last)))
                .min(),
        }
    }

    /// When a project whose bookkeeping is not watched reads its worktree
    /// list again.
    fn list_due(tracked: &Tracked, last_scan: Instant) -> Instant {
        let listed = tracked.local.as_ref().and_then(|local| local.listed_at);
        tracked.seen_until(listed.unwrap_or(last_scan)) + IDLE_POLL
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
            Some(_) => git_watch::Change {
                worktrees: worktrees
                    .filter(|worktree| {
                        tracked.files_unwatched(worktree) && self.worktree_live(worktree)
                    })
                    .map(|worktree| worktree.id)
                    .collect(),
                ..git_watch::Change::default()
            },
            // No event announces a commit or a fetch here, so each poll also
            // reads the refs: two processes, against one per worktree.
            None => git_watch::Change {
                worktrees: worktrees
                    .filter(|worktree| self.worktree_due(tracked, worktree, last) <= soon)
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

    /// Has each worktree read whose files are not known to be watched and whose
    /// status is stale, as someone comes to look at the board, and says whether
    /// a scan is wanted for it now. Cards that stay in view are not read again
    /// on a timer.
    fn read_stale(&mut self, now: Duration) -> bool {
        for tracked in self.projects.values_mut() {
            tracked.looked_at = Some(now);
        }
        self.queue_stale()
    }

    /// Adds the next worktrees that were stale when someone came to look to
    /// each project's pending change, and says whether there were any. As in
    /// [`queue_polls`](Self::queue_polls), a project still scanning waits, and
    /// so does one whose first scan is to come: it may go by statuses that are
    /// stale.
    fn queue_stale(&mut self) -> bool {
        let stale = self
            .projects
            .iter()
            .filter(|(_, tracked)| !tracked.scanning && tracked.local.is_some())
            .filter_map(|(repository, tracked)| {
                Some((repository.clone(), self.stale(tracked, tracked.looked_at?)))
            })
            .collect::<Vec<_>>();
        let mut queued = false;
        for (repository, worktrees) in stale {
            let tracked = self.projects.get_mut(&repository).expect("listed above");
            if worktrees.is_empty() {
                tracked.looked_at = None;
                continue;
            }
            queued = true;
            tracked
                .pending
                .get_or_insert_with(Default::default)
                .merge(git_watch::Change {
                    worktrees,
                    ..git_watch::Change::default()
                });
        }
        queued
    }

    /// The worktrees of `tracked` that were stale at `looked_at` and have not
    /// been read since, up to [`STALE_READS`]. Those something happened in
    /// last come first: they are the likeliest to have moved and to be looked
    /// at.
    fn stale(&self, tracked: &Tracked, looked_at: Duration) -> BTreeSet<WorktreeId> {
        let Some(local) = &tracked.local else {
            return BTreeSet::new();
        };
        let now = now_unix_ms();
        let mut stale = local
            .worktrees
            .iter()
            .filter(|worktree| tracked.files_unwatched(worktree))
            .map(|worktree| (self.quiet(worktree, now), worktree))
            .filter(|(quiet, worktree)| {
                looked_at.saturating_sub(worktree.status_asked_at) >= stale_after(*quiet)
            })
            .map(|(quiet, worktree)| (quiet, worktree.id))
            .collect::<Vec<_>>();
        stale.sort_unstable();
        stale.truncate(STALE_READS);
        stale.into_iter().map(|(_, id)| id).collect()
    }

    /// How long nothing is known to have happened in `worktree`, by an agent,
    /// Git or an edit. One nothing at all is known of may have just changed.
    fn quiet(&self, worktree: &scan::Worktree, now_unix_ms: u64) -> Duration {
        let worked = self.session_activity.get(&worktree.path).copied();
        let last = worked.max(worktree.changed_at_unix_ms());
        Duration::from_millis(last.map_or(0, |at| now_unix_ms.saturating_sub(at)))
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

    /// When a project whose bookkeeping is not watched reads `worktree`'s
    /// status again.
    fn worktree_due(
        &self,
        tracked: &Tracked,
        worktree: &scan::Worktree,
        last_scan: Instant,
    ) -> Instant {
        let read = worktree.status_read_at.unwrap_or(last_scan);
        if self.worktree_live(worktree) {
            read + ACTIVE_POLL
        } else {
            tracked.seen_until(read) + IDLE_POLL
        }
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

/// How old a status is no longer shown to someone who comes to look, in a
/// worktree nothing has happened in for `quiet`.
fn stale_after(quiet: Duration) -> Duration {
    (quiet / STALE_FRACTION).clamp(STALE_SOONEST, STALE_LATEST)
}

/// The connections watching the board and what they were last sent.
#[derive(Default)]
struct Publication {
    watchers: BTreeMap<ClientId, Weak<DeliveryQueue>>,
    revision: u64,
    /// The last board sent and when. A successful pin write clears it so the
    /// next board confirms the write by revision, and so does news of who
    /// holds the cards, which windows then ask for.
    sent: Option<(Arc<Board>, Instant)>,
    /// Which holders the last board was sent with.
    holders: u64,
}

impl Publication {
    /// Makes `board` the watchers' board, sending it to all but `except` when
    /// it says something new or a pin write needs confirmation. One that only
    /// read the same facts again waits until [`CONFIRMED_AGAIN`] after the
    /// last board; the time left is returned while it does.
    fn offer_arc(
        &mut self,
        host: &SharedHost,
        board: Arc<Board>,
        except: Option<ClientId>,
        now: Instant,
    ) -> Option<Duration> {
        if let Some((sent, at)) = &self.sent
            && sent.same_without_read_times(&board)
        {
            let read_again = !sent.same_except_generated_at(&board);
            let wait = (*at + CONFIRMED_AGAIN).saturating_duration_since(now);
            if !read_again {
                return None;
            }
            if !wait.is_zero() {
                return Some(wait);
            }
        }
        self.sent = Some((Arc::clone(&board), now));
        self.revision += 1;
        let proof = host.proof_arc();
        let revision = self.revision;
        super::delivery::publish_retaining(&proof, &mut self.watchers, except.as_ref(), || {
            ServerMessage::WorkBoard {
                revision,
                board: Box::new((*board).clone()),
            }
        });
        None
    }

    fn offer(
        &mut self,
        host: &SharedHost,
        board: &Board,
        except: Option<ClientId>,
        now: Instant,
    ) -> Option<Duration> {
        self.offer_arc(host, Arc::new(board.clone()), except, now)
    }
}

/// Cached canonicalized working directories for live sessions, keyed by
/// session ID and raw path so repeated board assemblies skip redundant
/// `canonicalize` syscalls.
type CanonicalSessionDirs = Mutex<HashMap<crate::model::TerminalId, (PathBuf, PathBuf)>>;

struct Inner {
    host: Weak<HostLock>,
    shared: Mutex<Shared>,
    /// Signalled whenever a scan or poll completes; requests wait on it.
    updated: Condvar,
    scanner: Signal,
    project_generation: AtomicU64,
    /// The settings changed since the scanner last read them.
    settings_changed: AtomicBool,
    forge: Signal,
    /// Wakes the publisher when the board may have changed.
    publisher: Signal,
    /// Held while a board is assembled and sent, so watchers receive boards
    /// in the order their facts were read.
    publication: Mutex<Publication>,
    session_dirs: CanonicalSessionDirs,
    jobs: Jobs<Job>,
    /// The cards the last board assembled had no size for.
    unmeasured: Jobs<sizes::Unmeasured>,
    /// `None` when the store could not be opened: the board still works, but
    /// pins and session history last only as long as the daemon.
    store: Mutex<Option<store::Store>>,
    /// The pull requests of conversations a window is watching.
    conversations: conversations::Conversations,
    /// Which session last worked on each pull request and branch.
    holders: holders::Holders,
    /// Sends problems of pull requests back to the agents that hold them.
    send_back: send_back::Shared,
    #[cfg(target_os = "linux")]
    dead_locks: dead_locks::Held,
    cancellation: CancellationToken,
}

pub(super) const FILE_NAME: &str = "work.sqlite3";

/// Opens the copy at `path` and reads what a start does.
pub(super) fn try_out(path: &Path) -> Result<(), String> {
    let mut store = store::Store::open(path)?;
    store.pins()?;
    store.session_activity()?;
    store.tickets()?;
    store.statuses(Path::new("/try-out/1"))?;
    Ok(())
}

/// Writes to the copy at `path` as the board does.
pub(super) fn try_writing(path: &Path) -> Result<(), String> {
    let mut store = store::Store::open(path)?;
    let repositories = ["/try-out/1", "/try-out/2"].map(PathBuf::from);
    let [first, second] = &repositories;
    let pins = [
        (first, "branch:1"),
        (first, "branch:2"),
        (second, "branch:1"),
    ];
    let tickets = ["try-out:1", "try-out:2"];
    for (at, column) in [(1, Column::InReview), (2, Column::Stale)] {
        for (repository, item) in pins {
            store.set_pin(repository, item, Some(column))?;
        }
        let ticket = store::Ticket {
            identifier: "TRY-1".into(),
            title: format!("Try-out {at}"),
            url: "https://linear.app".into(),
        };
        for reference in tickets {
            store.save_ticket(reference, &ticket)?;
        }
        for repository in &repositories {
            // Only its age ever deletes this one.
            store.save_forge_snapshot(repository, at, "{}")?;
            let status = store::Status {
                worktree: repository.join("worktree"),
                asked_at_unix_ms: at,
                evidence: at,
                branch: Some("try-out".into()),
                head: None,
                dirty: Dirty::default(),
            };
            store.keep_statuses(repository, std::slice::from_ref(&status), &[], false, false)?;
            if store.statuses(repository)? != [status] {
                return Err("a status isn't kept".into());
            }
        }
        store.record_session_activity(&repositories.clone().map(|path| (path, at)), 0)?;
        let (pinned, named, active) = (store.pins()?, store.tickets()?, store.session_activity()?);
        if pins
            .iter()
            .any(|&(path, item)| pinned.get(&(path.clone(), item.to_owned())) != Some(&column))
            || tickets
                .iter()
                .any(|&reference| named.get(reference) != Some(&ticket))
            || repositories
                .iter()
                .any(|path| active.get(path) != Some(&at))
        {
            return Err("a change isn't kept".into());
        }
    }
    for (repository, item) in pins {
        store.set_pin(repository, item, None)?;
    }
    for reference in tickets {
        store.forget_ticket(reference)?;
    }
    for repository in &repositories {
        store.keep_statuses(repository, &[], &[], true, false)?;
    }
    // Everything older than what was recorded above.
    store.record_session_activity(&[], 3)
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
            .join(FILE_NAME);
        Self::start_with(host, store::Store::open_or_repair(&path))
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
        let holders = handle.clone();
        service.threads.push(
            std::thread::Builder::new()
                .name("work-holders".into())
                .spawn(move || holders.holder_loop())
                .map_err(|error| error.to_string())?,
        );
        let send_back = handle.clone();
        service.threads.push(
            std::thread::Builder::new()
                .name("work-send-back".into())
                .spawn(move || send_back.send_back_loop())
                .map_err(|error| error.to_string())?,
        );
        let lookups = handle.clone();
        service.threads.push(
            std::thread::Builder::new()
                .name("work-lookups".into())
                .spawn(move || lookups.lookup_loop())
                .map_err(|error| error.to_string())?,
        );
        let publisher = handle.clone();
        service.threads.push(
            std::thread::Builder::new()
                .name("work-publisher".into())
                .spawn(move || publisher.publish_loop())
                .map_err(|error| error.to_string())?,
        );
        let sizes = handle.clone();
        service.threads.push(
            std::thread::Builder::new()
                .name("work-sizes".into())
                .spawn(move || sizes.size_loop())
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

    /// The same, for no host, that keeps what it is told at `path`.
    pub(super) fn kept_at(path: &Path) -> Self {
        Self::load(Weak::new(), Some(store::Store::open(path).unwrap()), 7)
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        self.handle.0.cancellation.cancel();
        self.handle.0.scanner.stop();
        self.handle.0.forge.stop();
        self.handle.0.publisher.stop();
        self.handle.0.conversations.signal.stop();
        self.handle.0.holders.signal.stop();
        self.handle.0.send_back.signal.stop();
        self.handle.0.conversations.lookups.stop();
        self.handle.0.jobs.stop();
        self.handle.0.unmeasured.stop();
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
        #[cfg(target_os = "linux")]
        self.handle.0.dead_locks.stop();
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

/// The time since boot, which counts sleep as an age or a day's wait has to.
/// None passed where it can't be read.
fn since_boot() -> Duration {
    crate::process::clock::since_boot().unwrap_or_default()
}

/// The time since the Unix epoch, for ages that go on from one daemon to the
/// next. It counts sleep, and setting the computer's clock doesn't move it
/// while the daemon runs.
fn steady_now() -> Duration {
    static STARTED: OnceLock<(Duration, Duration)> = OnceLock::new();
    let boot = since_boot();
    let (at, started) = *STARTED.get_or_init(|| (Duration::from_millis(now_unix_ms()), boot));
    at + boot.saturating_sub(started)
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

/// The open projects as they were saved, whatever is on disk now.
fn saved_projects(host: &SharedHost) -> Result<Vec<ModelProject>, String> {
    agent_execution::registry(host)?
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .projects()
}

/// The common Git directory of the project kept under `key`, never of a
/// repository around it.
fn git_directory(key: &Path) -> Result<PathBuf, String> {
    crate::project_location::recorded_repository(key)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| format!("{} has no Git repository", key.display()))
}

/// The open projects as they are on disk: one whose folder no longer has a
/// `.git` of its own is a plain folder. Not for use under a lock.
fn open_projects(host: &SharedHost) -> Result<Vec<ModelProject>, String> {
    let mut projects = saved_projects(host)?;
    for project in &mut projects {
        if project.kind == ProjectKind::Git
            && matches!(
                crate::project_location::recorded_repository(&project.repository),
                Ok(None)
            )
        {
            project.kind = ProjectKind::Folder;
        }
    }
    Ok(projects)
}

/// Live sessions with their directories canonicalized, so a session started
/// through a symlink still lands on its worktree. The sessions of
/// automations that answer permission prompts are left out: they decide for
/// the person, and are not their work. Only a `shown` one is named and says
/// what it is doing by everything known of it, which costs far more to read.
#[cfg(test)]
fn live_sessions(host: &SharedHost, shown: bool) -> Vec<board::LiveSession> {
    live_sessions_with_cache(host, shown, None)
}

fn live_sessions_with_cache(
    host: &SharedHost,
    shown: bool,
    dir_cache: Option<&CanonicalSessionDirs>,
) -> Vec<board::LiveSession> {
    let live = agent_execution::live_sessions(host);
    let standings: HashMap<_, _> = if shown {
        agent_execution::standings_of(host, &live)
            .into_iter()
            .collect()
    } else {
        HashMap::new()
    };
    let (reviewers, mut names) = agent_execution::registry(host)
        .and_then(|registry| {
            let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
            let names: HashMap<_, _> = if shown {
                let ids: Vec<_> = live.iter().map(|live| live.id).collect();
                match registry.saved_names_batch(&ids) {
                    Ok(saved) => live
                        .iter()
                        .filter_map(|live| {
                            let name = saved
                                .get(&live.id)
                                .and_then(|saved| live.name(saved))
                                .or_else(|| live.terminal_title.clone())?;
                            Some((live.id, name))
                        })
                        .collect(),
                    Err(_) => live
                        .iter()
                        .filter_map(|live| Some((live.id, live.shown_name(&registry)?)))
                        .collect(),
                }
            } else {
                HashMap::new()
            };
            let answering = registry.only_prompt_answering_automations()?;
            let reviewers: HashSet<_> = registry
                .agents_hosting(live.iter().map(|live| live.id))?
                .iter()
                .filter(|agent| {
                    matches!(
                        agent.origin,
                        crate::agent_execution::Origin::Automation { id } if answering.contains(&id)
                    )
                })
                .filter_map(|agent| agent.session.as_ref().map(|session| session.id()))
                .collect();
            Ok((reviewers, names))
        })
        .unwrap_or_default();
    let mut dirs = dir_cache.map(|cache| cache.lock().unwrap_or_else(|p| p.into_inner()));
    if let Some(cache) = dirs.as_mut() {
        let live_ids: HashSet<_> = live.iter().map(|session| session.id).collect();
        cache.retain(|id, _| live_ids.contains(id));
    }
    live.into_iter()
        .filter(|live| !reviewers.contains(&live.id))
        .map(|live| {
            let directory = if let Some(cache) = dirs.as_mut() {
                if let Some((raw, canonical)) = cache.get(&live.id)
                    && *raw == live.directory
                {
                    canonical.clone()
                } else {
                    match std::fs::canonicalize(&live.directory) {
                        Ok(canonical) => {
                            cache.insert(live.id, (live.directory, canonical.clone()));
                            canonical
                        }
                        Err(_) => live.directory,
                    }
                }
            } else {
                std::fs::canonicalize(&live.directory).unwrap_or(live.directory)
            };
            board::LiveSession {
                id: live.id,
                provider: live.provider,
                title: names.remove(&live.id),
                state: live.state,
                background: live.background,
                standing: standings.get(&live.id).copied(),
                directory,
            }
        })
        .collect()
}

impl Handle {
    /// A committed workspace edit changed the project rows the scanner uses.
    pub(super) fn projects_changed(&self) {
        self.0.project_generation.fetch_add(1, Ordering::Release);
        self.0.scanner.notify();
    }

    /// The settings file changed here, so it isn't left until its next look.
    pub(super) fn settings_changed(&self) {
        self.0.settings_changed.store(true, Ordering::Release);
        self.0.scanner.notify();
    }

    /// Asks GitHub about merging a pull request, or merges it. Only a request
    /// of the person, or of an agent with Full approvals, reaches this.
    pub(super) fn merging(
        &self,
        request: crate::github::merging::Request,
        asked: Instant,
    ) -> crate::github::merging::Reply {
        use crate::github::merging::{Reply, Request};
        let key = match &request {
            Request::Ask(asked) => asked.pull_request.clone(),
            Request::Merge(confirmed) => confirmed.pull_request.clone(),
        };
        let reply = crate::github::GitHubService::system("gh").merging(
            request,
            asked,
            &self.0.cancellation,
        );
        if let Reply::Merged { pull_request, read } = &reply {
            self.pull_request_merged(&key, pull_request, *read);
        }
        reply
    }

    /// `key` was merged here, so what shows it says so without waiting for its
    /// next turn to be asked about.
    fn pull_request_merged(
        &self,
        key: &crate::github::PullRequestKey,
        merged: &crate::github::PullRequest,
        read: Option<crate::work::Read>,
    ) {
        let key = crate::pull_request_signals::PullRequestKeyOrd::from(key);
        self.conversation_pull_request_merged(&key, merged, read);
        for tracked in self.shared().projects.values_mut() {
            if tracked.snapshot.as_ref().is_some_and(|snapshot| {
                crate::pull_request_signals::RepoKeyOrd::from(&snapshot.repository)
                    == key.repository
            }) {
                tracked.poll_requested = true;
                tracked.fresh_requested = true;
            }
        }
        self.0.forge.notify();
    }

    /// Associations from the last successful local and forge reads. Candidate
    /// paging does not start or wait for a Work scan.
    pub(super) fn candidate_pull_request_worktrees(&self) -> Vec<(PathBuf, PathBuf, String)> {
        let projects: Vec<_> = self
            .shared()
            .projects
            .iter()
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

    /// The merged pull requests of branches checked out in a project's
    /// worktrees, other than its main checkout, from the last successful
    /// local and forge reads. Only a worktree still at the very commit that
    /// merged counts: the merge has everything it committed.
    pub(super) fn merged_worktrees(&self) -> Vec<crate::automations::merges::Merge> {
        let projects: Vec<_> = self
            .shared()
            .projects
            .iter()
            .filter_map(|(repository, tracked)| {
                Some((
                    repository.clone(),
                    tracked.local.clone()?,
                    tracked.snapshot.clone()?,
                ))
            })
            .collect();
        projects
            .iter()
            .flat_map(|(project, local, snapshot)| merges::of(project, local, snapshot))
            .collect()
    }

    /// Snapshot of open projects, which have completed both local and forge
    /// reads, and merged non-primary unlocked worktrees ready for inspection.
    /// One whose last scan failed counts as unread: worktrees that are out of
    /// reach with it are not gone.
    fn merged_worktree_scan(&self) -> MergedWorktreeScan {
        let shared = self.shared();
        let projects_loaded = shared.projects_loaded;
        let open_projects: BTreeSet<PathBuf> = shared.projects.keys().cloned().collect();
        let scanned: Vec<_> = shared
            .projects
            .iter()
            .filter(|(_, tracked)| tracked.scan_error.is_none())
            .filter_map(|(repository, tracked)| {
                Some((
                    repository.clone(),
                    tracked.local.clone()?,
                    tracked.snapshot.clone()?,
                ))
            })
            .collect();
        drop(shared);
        let scanned_projects: BTreeSet<PathBuf> = scanned
            .iter()
            .map(|(repository, _, _)| repository.clone())
            .collect();
        let candidates = scanned
            .iter()
            .flat_map(|(project, local, snapshot)| merges::candidates(project, local, snapshot))
            .collect();
        MergedWorktreeScan {
            projects_loaded,
            open_projects,
            scanned_projects,
            candidates,
        }
    }

    fn project_generation(&self) -> u64 {
        self.0.project_generation.load(Ordering::Acquire)
    }

    fn load(host: Weak<HostLock>, mut store: Option<store::Store>, stale_after_days: u16) -> Self {
        let mut shared = Shared {
            projects: BTreeMap::new(),
            projects_loaded: false,
            listings: forge::Listings::default(),
            pins: Arc::default(),
            session_activity: Arc::default(),
            sizes: Arc::default(),
            in_use: Arc::default(),
            edited: false,
            tickets: Arc::default(),
            linear_unavailable: None,
            refresh_tickets: false,
            stale_after_days,
            board_read_at: None,
            watching: false,
        };
        if let Some(store) = &mut store {
            let restored = (|| -> Result<(), String> {
                shared.pins = Arc::new(store.pins()?);
                shared.session_activity = Arc::new(store.session_activity()?);
                shared.tickets = Arc::new(store.tickets()?);
                Ok(())
            })();
            if let Err(error) = restored {
                tracing::warn!(%error, "the Work board store could not be read");
            }
        }
        let cancellation = CancellationToken::new();
        Self(Arc::new(Inner {
            host,
            shared: Mutex::new(shared),
            updated: Condvar::new(),
            scanner: Signal::default(),
            project_generation: AtomicU64::new(1),
            settings_changed: AtomicBool::new(false),
            forge: Signal::default(),
            publisher: Signal::default(),
            publication: Mutex::new(Publication::default()),
            session_dirs: Mutex::new(HashMap::new()),
            jobs: Jobs::default(),
            unmeasured: Jobs::default(),
            holders: holders::Holders::new(store.is_some()),
            send_back: send_back::Shared::default(),
            #[cfg(target_os = "linux")]
            dead_locks: dead_locks::Held::with_cancellation(cancellation.clone()),
            store: Mutex::new(store),
            conversations: conversations::Conversations::default(),
            cancellation,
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

    /// What the store has of each project in `missing`.
    fn restore<'a>(&self, missing: &[&'a Path]) -> BTreeMap<&'a Path, Restored> {
        let rows = self
            .store(|store| {
                Ok(missing
                    .iter()
                    .map(|&repository| {
                        let snapshot = store.forge_snapshot(repository).unwrap_or_else(|error| {
                            tracing::warn!(%error, "the Work board forge snapshot could not be read");
                            None
                        });
                        let statuses = store.statuses(repository).unwrap_or_else(|error| {
                            tracing::warn!(%error, "the Work board statuses could not be read");
                            Vec::new()
                        });
                        (repository, snapshot, statuses)
                    })
                    .collect::<Vec<_>>())
            })
            .unwrap_or_default();
        rows.into_iter()
            .map(|(repository, snapshot, statuses)| {
                // A listing written in an older format is polled again.
                let forge = snapshot
                    .and_then(|(at, snapshot)| Some((at, serde_json::from_str(&snapshot).ok()?)));
                (repository, Restored { forge, statuses })
            })
            .collect()
    }

    /// Has tickets that couldn't be read tried again while the board is read.
    pub(super) fn retry_tickets(&self) {
        self.shared().refresh_tickets = true;
    }

    #[cfg(test)]
    pub(super) fn process(&self, host: &SharedHost, request: Request) -> Result<Response, String> {
        self.process_for(
            host,
            super::worktree_removal::RemovalCaller::Unknown,
            request,
        )
    }

    pub(super) fn process_for(
        &self,
        host: &SharedHost,
        caller: super::worktree_removal::RemovalCaller,
        request: Request,
    ) -> Result<Response, String> {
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
                .remove_for(host, &removal, caller)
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
                    restored = self.restore(&missing);
                    shared = self.shared();
                    if self.project_generation() != before {
                        continue;
                    }
                    self.0.scanner.notify();
                }
                // Restore only when creating a project. Another request may
                // already have tracked it while we read the store.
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

    /// The board of `scope` as last read, for one question about it: it waits
    /// for a project's first scan, but doesn't have GitHub polled as a board
    /// somebody looks at does.
    pub(super) fn glance(&self, host: &SharedHost, scope: &Scope) -> Result<Board, String> {
        let (selected, shared) = self.trackable_projects(true, || self.resolve(host, scope))?;
        self.wait_for(&selected, false, false, shared);
        Ok(self.assemble(host, &selected))
    }

    /// The board of the open project at `repository` as it stands, without
    /// waiting for anything: one not scanned yet has nothing on it. Also says
    /// whether its pull requests are as GitHub had them within `recent`. Where
    /// not, they are read again, unless GitHub was failing or refusing reads:
    /// then what was read before is all there is.
    pub(super) fn last_read(
        &self,
        host: &SharedHost,
        repository: &Path,
        recent: Duration,
    ) -> Result<(Board, bool), String> {
        let selected = self.resolve(host, &Scope::Project(repository.to_owned()))?;
        let now = now_unix_ms();
        let recent = u64::try_from(recent.as_millis()).unwrap_or(u64::MAX);
        let mut current = true;
        {
            let mut shared = self.shared();
            for project in &selected {
                let Some(tracked) = shared.projects.get_mut(&project.repository) else {
                    continue;
                };
                // By the wall clock, which goes on while the machine sleeps.
                let old = match &tracked.forge {
                    Forge::Synced {
                        at_unix_ms,
                        error: None,
                    } => now.saturating_sub(*at_unix_ms) >= recent,
                    Forge::Pending => true,
                    _ => false,
                };
                if old {
                    tracked.poll_requested = true;
                    current = false;
                }
            }
        }
        if !current {
            self.0.forge.notify();
        }
        Ok((self.assemble(host, &selected), current))
    }

    /// The board of the open project at `repository` as it stands: nothing is
    /// waited for or read again.
    pub(super) fn as_it_stands(
        &self,
        host: &SharedHost,
        repository: &Path,
    ) -> Result<Board, String> {
        let selected = self.resolve(host, &Scope::Project(repository.to_owned()))?;
        Ok(self.assemble(host, &selected))
    }

    /// Waits, within a bound, for what a board of `selected` needs: each
    /// project's first scan, and with `fresh` a scan and a forge poll that
    /// start after this call. It also has GitHub polled for projects that
    /// nobody has read for a while.
    fn settle(&self, selected: &[ModelProject], fresh: bool, shared: MutexGuard<'_, Shared>) {
        self.wait_for(selected, fresh, true, shared);
    }

    /// As [`settle`](Self::settle); without `watched`, GitHub is only polled
    /// where that is waited for.
    fn wait_for(
        &self,
        selected: &[ModelProject],
        fresh: bool,
        watched: bool,
        mut shared: MutexGuard<'_, Shared>,
    ) {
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
                if watched
                    && tracked.failures == 0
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

    /// The board of `selected` from the latest facts, without waiting. Cards
    /// that lack a size are measured for a later one.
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
        let sizes = shared.sizes.clone();
        let tickets = shared.tickets.clone();
        let linear_unavailable = shared.linear_unavailable.clone();
        let stale_after_days = shared.stale_after_days;
        drop(shared);
        let sessions = live_sessions_with_cache(host, true, Some(&self.0.session_dirs));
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
        let board = board::assemble(
            &views,
            &board::Context {
                now_unix_ms: now_unix_ms(),
                stale_after_days,
                pins: &pins,
                session_activity: &session_activity,
                sizes: &sizes,
                sessions: &sessions,
                tickets: &tickets,
                linear_unavailable: linear_unavailable.as_deref(),
            },
        );
        self.0
            .unmeasured
            .replace(sizes::unmeasured(&board, &views, &sizes), |waiting| {
                views
                    .iter()
                    .all(|project| project.repository != waiting.repository)
            });
        board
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
            shared.read_stale(steady_now())
        };
        if stale {
            self.0.scanner.notify();
        }
        // Assembled while subscribed, so no later change can miss this
        // client; the others are sent the same board if it is new to them.
        let board = self.assemble(host, &selected);
        publication.offer(host, &board, Some(client), Instant::now());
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
        self.0.send_back.signal.notify();
        if let Some(host) = self.0.host.upgrade() {
            super::automations::merges::wake(&host);
            merged_notices::wake(&host);
        }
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
            // Only a change, a new watcher, the clock moving a card, a size to
            // try again or a board held back wakes this thread.
            self.0.publisher.wait(observed, wait);
            std::thread::sleep(PUBLISH_FLOOR.saturating_sub(started.elapsed()));
        }
    }

    /// Sends watchers the board when it changed, and says how long it may
    /// wait for the next change: until the clock moves a card, or a size to
    /// try again or a board held back is due, or, with nobody watching, until
    /// a watcher arrives.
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
        let holders = self.0.holders.revision();
        if publication.holders != holders {
            publication.holders = holders;
            publication.sent = None;
        }
        let board = Arc::new(self.assemble(host, &selected));
        let held = publication.offer_arc(host, Arc::clone(&board), None, Instant::now());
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
            .min(held.unwrap_or(UNWATCHED))
            .min(sizes::retried_in(&self.shared().sizes).unwrap_or(UNWATCHED))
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
            .ok_or_else(|| "This branch or pull request is no longer listed".into())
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
            .ok_or("Pins cannot be saved: their store is unavailable")?;
        {
            let mut shared = self.shared();
            let entry = (item.project.clone(), key);
            let pins = Arc::make_mut(&mut shared.pins);
            match column {
                Some(column) => pins.insert(entry, column),
                None => pins.remove(&entry),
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
                // These change files, so never in another repository that the
                // project's `.git` names now.
                let common = git_directory(&job.repository)?;
                crate::worktree_cleanup::recover(&common);
                #[cfg(target_os = "linux")]
                self.0.dead_locks.clear(&common, job.first);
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
        let edited = match (&job.previous, &result) {
            (Some(before), Ok(local)) => local.edited_since(before),
            _ => false,
        };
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
                // Conversations may have been told the project has no
                // repository while it could not be read.
                let recovered = tracked.scan_error.take().is_some();
                // Each scan tries again, and mostly fails the same way.
                if let Some(error) = &local.plan_error
                    && tracked
                        .local
                        .as_ref()
                        .is_none_or(|before| before.plan_error.as_ref() != Some(error))
                {
                    tracing::warn!(%error, project = %tracked.name, "the Work board could not plan which files to watch");
                }
                tracked.local = Some(Arc::new(local));
                tracked.kept = None;
                if job.change.directories {
                    tracked.directories_scan = job.sequence;
                }
                if job.full && job.sequence > tracked.fetched_at_scan {
                    tracked.last_full_scan = tracked.last_scan;
                }
                changed || recovered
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
            // What an earlier daemon wrote down can be older than a pin.
            && tracked.last_poll.is_some()
            && matches!(
                tracked.forge,
                Forge::Synced { error: None, .. } | Forge::NotGitHub
            );
        shared.edited |= edited;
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
        if !stale.is_empty() {
            Arc::make_mut(&mut shared.pins)
                .retain(|(project, item), _| *project != job.repository || !stale.contains(item));
        }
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
            // What GitHub had when a daemon last ran now has its branches.
            if let Some(host) = self.0.host.upgrade() {
                super::automations::merges::listing_changed(&host);
            }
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
        scanner.keep_statuses(self);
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
        self.keep_listings();
    }

    /// Writes down the listings that changed since they last were.
    fn keep_listings(&self) {
        let changed = self
            .shared()
            .projects
            .iter()
            .filter(|(_, tracked)| tracked.forge_snapshot_dirty)
            .filter_map(|(repository, tracked)| {
                let Forge::Synced { at_unix_ms, .. } = tracked.forge else {
                    return None;
                };
                let snapshot = tracked.snapshot.clone()?;
                Some((repository.clone(), tracked.id, at_unix_ms, snapshot))
            })
            .collect::<Vec<_>>();
        for (repository, id, synced_at, snapshot) in changed {
            if let Some(json) = listing_json(&snapshot) {
                self.persist_forge_poll(&repository, id, synced_at, Some(&json));
            }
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
            let (
                mut memory,
                previous_snapshot,
                snapshot_dirty,
                last_snapshot_write,
                last_activity_write,
            ) = {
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
                    tracked.last_forge_snapshot_write,
                    tracked.last_forge_activity_write,
                )
            };
            let outcome = poll(&target, &mut memory, freshness, &self.0.cancellation);
            let synced_at = now_unix_ms();
            let listing_changed = matches!(
                &outcome,
                forge::Outcome::Synced(snapshot)
                    if !previous_snapshot
                        .as_deref()
                        .is_some_and(|previous| previous.same_content(snapshot))
            );
            let snapshot_changed = matches!(
                &outcome,
                forge::Outcome::Synced(snapshot) if previous_snapshot.as_deref() != Some(snapshot)
            );
            let relisted = matches!(
                &outcome,
                forge::Outcome::Synced(snapshot)
                    if !previous_snapshot
                        .as_deref()
                        .is_some_and(|previous| previous.same_pull_requests(snapshot))
            );
            let snapshot_dirty = snapshot_dirty || snapshot_changed;
            // Due until it is written down, should that fail now.
            let last_snapshot_write = last_snapshot_write.filter(|_| !relisted);
            let snapshot_due = snapshot_dirty
                && last_snapshot_write.is_none_or(|at| at.elapsed() >= LISTING_STAMP);
            let serialized = match &outcome {
                forge::Outcome::Synced(snapshot) if snapshot_due => listing_json(snapshot),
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
            tracked.last_forge_snapshot_write = last_snapshot_write;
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
            self.tie_items(&target.repository);
            self.changed();
            if listing_changed && let Some(host) = self.0.host.upgrade() {
                super::automations::merges::listing_changed(&host);
            }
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
            let mut shared = self.shared();
            shared.board_being_read().then(|| {
                (
                    shared.wanted_tickets(),
                    shared.tickets.clone(),
                    std::mem::take(&mut shared.refresh_tickets),
                )
            })
        };
        if let Some((wanted, shown, refresh)) = wanted {
            if refresh {
                tickets.ask_again();
            }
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
            if !round.gone.is_empty() || !round.resolved.is_empty() {
                let tickets = Arc::make_mut(&mut shared.tickets);
                for reference in &round.gone {
                    tickets.remove(reference);
                }
                tickets.extend(round.resolved);
            }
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
            let now = Some(Instant::now());
            if serialized.is_some() {
                tracked.forge_snapshot_dirty = false;
                tracked.last_forge_snapshot_write = now;
            }
            tracked.last_forge_activity_write = now;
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
    /// The statuses the store has, and when they were last brought up to date.
    kept: HashMap<ProjectId, KeptStatuses>,
    kept_at: Option<Instant>,
    /// It still has a worktree as clean that was [edited](Shared::edited).
    edited: bool,
}

/// Which statuses of one project have been written down.
struct KeptStatuses {
    /// The scan they are from.
    scan: u64,
    /// When each was asked for.
    asked_at: HashMap<PathBuf, Duration>,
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
        if handle.0.settings_changed.swap(false, Ordering::AcqRel)
            || self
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
            } else {
                drop(shared);
            }
            merged_notices::settings_changed(host);
            handle.0.send_back.signal.notify();
        }
        self.drain(handle);
        if self
            .sampled
            .is_none_or(|sampled| sampled.elapsed() >= Self::sample_interval(handle))
        {
            self.sampled = Some(now);
            self.sample(handle, host);
        }
        if self.owes_statuses(handle) {
            self.keep_statuses(handle);
        }
        self.dispatch(handle);
        self.configure(handle);
        self.next(handle)
    }

    /// Tracks the open Git projects, forgetting closed ones. One whose `.git`
    /// is gone stays: its disk may only be unmounted, and nothing would track
    /// it again once it is back. Until then its scans fail and are retried.
    fn refresh_projects(&self, handle: &Handle, host: &SharedHost) -> bool {
        let (projects, mut shared) = match handle.trackable_projects(true, || {
            let mut projects = saved_projects(host)?;
            projects.retain(|project| project.kind == ProjectKind::Git);
            Ok(projects)
        }) {
            Ok(tracked) => tracked,
            Err(error) => {
                tracing::debug!(%error, "the Work board could not read the open projects");
                return false;
            }
        };
        shared.projects_loaded = true;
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
            store.prune_forge_snapshots(active.iter().map(PathBuf::as_path))?;
            store.prune_statuses(active.iter().map(PathBuf::as_path))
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
            let first =
                change.coverage.is_some() && !std::mem::replace(&mut tracked.registered, true);
            if let Some(covered) = change.coverage {
                tracked.covered = covered;
                tracked.watch_recoverable = change.recoverable;
                if tracked.unwatched.is_some() && change.unwatched.is_none() {
                    tracked.watched_until = Some(Instant::now());
                }
                tracked.unwatched.clone_from(&change.unwatched);
            }
            if let Some(error) = &change.error {
                tracing::debug!(%error, project = %tracked.name, "the Work board polls this project");
            }
            if !change.worktrees.is_empty()
                || !change.untracked.is_empty()
                || change.references
                || change.topology
                || change.membership
            {
                let mut change = change.clone();
                change.coverage = None;
                change.error = None;
                // The first registration names every worktree, but the first
                // scan has read them, or compared them with an earlier
                // daemon's read. An edit in one whose files the plan
                // doesn't ask to watch goes unseen a moment later too, so
                // only a moved index, `HEAD` or configuration, which the
                // rescan compares, is worth reading it again for.
                if first
                    && tracked.unwatched.is_some()
                    && let Some(plan) = tracked.local.as_ref().and_then(|local| local.plan.as_ref())
                {
                    for worktree in &plan.worktrees {
                        if worktree.interest() == git_watch::Interest::Metadata {
                            change.worktrees.remove(&worktree.id);
                        }
                    }
                }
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
        let watched = handle.shared().watching;
        let sessions = live_sessions_with_cache(host, watched, Some(&handle.0.session_dirs));
        let now = now_unix_ms();
        let mut shared = handle.shared();
        let Shared {
            projects,
            session_activity,
            in_use: shared_in_use,
            ..
        } = &mut *shared;
        let worktrees = projects
            .values()
            .filter_map(|tracked| tracked.local.as_ref())
            .flat_map(|local| {
                local
                    .worktrees
                    .iter()
                    .map(|worktree| worktree.path.as_path())
            })
            .collect::<HashSet<_>>();
        let mut stamps = Vec::new();
        let mut in_use = BTreeSet::new();
        let mut working = false;
        let mut activity_updates = Vec::new();
        for session in &sessions {
            let Some(worktree) = session
                .directory
                .ancestors()
                .find_map(|folder| worktrees.get(folder).copied())
            else {
                continue;
            };
            in_use.insert(worktree.to_owned());
            // A build an agent left running is work in its checkout too.
            if !session.state.is_unfinished() && !session.state.runs_in_background() {
                continue;
            }
            working = true;
            let worktree_owned = worktree.to_owned();
            activity_updates.push(worktree_owned.clone());
            if self
                .stamped
                .get(worktree)
                .is_none_or(|stamped| stamped.elapsed() >= SESSION_STAMP)
            {
                self.stamped.insert(worktree_owned.clone(), Instant::now());
                stamps.push((worktree_owned, now));
            }
        }
        drop(worktrees);
        if !activity_updates.is_empty() {
            let activity = Arc::make_mut(session_activity);
            for worktree in activity_updates {
                activity.insert(worktree, now);
            }
        }
        // A worktree a session started or ended in is planned again, so its
        // files are watched while it is in use.
        if in_use != **shared_in_use {
            let moved = in_use
                .symmetric_difference(shared_in_use)
                .cloned()
                .collect::<BTreeSet<_>>();
            for tracked in projects.values_mut() {
                if tracked
                    .local
                    .iter()
                    .flat_map(|local| &local.worktrees)
                    .any(|worktree| moved.contains(&worktree.path))
                {
                    tracked.pending.get_or_insert_with(Default::default);
                }
            }
            *shared_in_use = Arc::new(in_use);
        }
        let horizon =
            now.saturating_sub(u64::from(crate::work::MAX_STALE_AFTER_DAYS) * crate::work::DAY_MS);
        if session_activity.values().any(|&at| at < horizon) {
            Arc::make_mut(session_activity).retain(|_, at| *at >= horizon);
        }
        drop(shared);
        if working || sessions != self.sessions {
            handle.0.publisher.notify();
        }
        if sessions != self.sessions {
            // Work of the steward queue may wait for an agent to finish.
            super::automations::merges::wake(host);
        }
        self.sessions = sessions;
        self.stamped
            .retain(|_, stamped| stamped.elapsed() < SESSION_STAMP);
        if !stamps.is_empty() {
            handle.store(|store| store.record_session_activity(&stamps, horizon));
        }
    }

    /// Whether the statuses are to be written down now.
    fn owes_statuses(&self, handle: &Handle) -> bool {
        self.kept_at
            .is_none_or(|kept| kept.elapsed() >= STATUS_STAMP)
            || handle.shared().edited
    }

    /// Writes down the statuses read since this last did, for the next daemon.
    fn keep_statuses(&mut self, handle: &Handle) {
        self.kept_at = Some(Instant::now());
        let mut shared = handle.shared();
        self.edited |= std::mem::take(&mut shared.edited);
        let scanned = shared
            .projects
            .iter()
            .filter_map(|(repository, tracked)| {
                let local = tracked.local.clone()?;
                Some((repository.clone(), tracked.id, tracked.scans, local))
            })
            .collect::<Vec<_>>();
        drop(shared);
        self.kept
            .retain(|id, _| scanned.iter().any(|(_, project, ..)| project == id));
        let edited = std::mem::take(&mut self.edited);
        for (repository, id, scan, local) in scanned {
            let before = self.kept.get(&id);
            if before.is_some_and(|before| before.scan == scan) {
                continue;
            }
            let mut asked_at = HashMap::with_capacity(local.worktrees.len());
            let mut read = Vec::new();
            for worktree in &local.worktrees {
                let kept = before.and_then(|before| before.asked_at.get(&worktree.path));
                if kept != Some(&worktree.status_asked_at) {
                    let Some(status) = local.status(worktree) else {
                        continue;
                    };
                    read.push(status);
                }
                asked_at.insert(worktree.path.clone(), worktree.status_asked_at);
            }
            let gone = before
                .iter()
                .flat_map(|before| before.asked_at.keys())
                .filter(|worktree| !asked_at.contains_key(*worktree))
                .cloned()
                .collect::<Vec<_>>();
            // An earlier daemon may have kept some that this one never saw.
            let all = before.is_none();
            let saved = (!all && read.is_empty() && gone.is_empty())
                || handle
                    .store(|store| store.keep_statuses(&repository, &read, &gone, all, edited))
                    .is_some();
            if saved {
                self.kept.insert(id, KeptStatuses { scan, asked_at });
            } else {
                self.edited = edited;
            }
        }
    }

    /// Hands due scans to the workers. A project already scanning keeps its
    /// changes pending for the next one.
    fn dispatch(&mut self, handle: &Handle) {
        let jobs = {
            let mut shared = handle.shared();
            shared.queue_polls(Instant::now());
            shared.queue_stale();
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
                    let (previous, change) = tracked.begin_scan();
                    Job {
                        repository: repository.clone(),
                        id: tracked.id,
                        first: tracked.local.is_none(),
                        previous,
                        change,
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
                        tracked.directories_scan,
                        !tracked.covered
                            && tracked.watch_recoverable
                            && tracked.scan_error.is_none(),
                    ),
                ))
            })
            .collect::<BTreeMap<_, _>>();
        // A plan read again the same asks for the same watches, unless a
        // directory it names has come into place since: the index identity it
        // also carries only saves its next census read.
        let unchanged = plans.len() == self.configured.len()
            && plans.iter().all(|(id, (plan, scan, directories, retry))| {
                self.configured.get(id).is_some_and(|configured| {
                    (Arc::ptr_eq(&configured.plan, plan) || configured.plan == *plan)
                        && *directories <= configured.scan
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
            monitor.configure(plans.values().map(|(plan, ..)| plan.clone()).collect());
            let attempted = Instant::now();
            self.configured = plans
                .into_iter()
                .map(|(id, (plan, scan, ..))| {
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
mod restart_tests;
#[cfg(test)]
mod sample_tests;
#[cfg(test)]
mod steward_tests;
#[cfg(test)]
mod watch_recovery_tests;

#[cfg(test)]
mod tests;
