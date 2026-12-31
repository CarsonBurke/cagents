//! The mutex around [`HostState`](super::state::HostState), instrumented so a
//! deadlock on it cannot be silent.
//!
//! Every client, chat actor, terminal callback and scheduler serializes on this
//! one lock, so a thread that never releases it stops the whole daemon while
//! the process stays alive and looks healthy. Two failures are turned into
//! something that recovers:
//!
//! - A thread locking it again while holding it panics instead of blocking
//!   forever. Only that thread's work is lost.
//! - With [`HostMutex::watch`], a single hold that keeps another thread
//!   waiting past a limit aborts the daemon. The abort leaves a core dump
//!   naming the holder, and the next daemon adopts the surviving holders.
//!
//! # Lock order
//!
//! Outermost first: the control gate, the agent gate, a workspace registry
//! connection's mutex, the database's [`WriteTurn`], that connection's
//! SQLite write lock, then this mutex.
//!
//! The workspace and agent execution registries are separate connections to
//! one database, so their mutexes do not serialize them: SQLite's write lock
//! on `workspace-model.sqlite3` does, and SQLite knows nothing of this mutex.
//! Some writes check live host state before they commit, taking this mutex
//! inside their write transaction. Others write while holding this mutex.
//! Two such threads on different connections would each wait for the lock
//! the other holds, until the connection's busy timeout failed the write,
//! stalling every user of the host meanwhile.
//!
//! A thread therefore takes the database's write turn whenever it writes the
//! database and holds this mutex, in either order: the turn first, then the
//! write or the host. Every connection to the file shares one turn, so only
//! one such thread runs at a time. Writes that never meet this mutex need no
//! turn, and reads never wait for a WAL writer.
//!
//! A commit made while holding this mutex, or whose guard holds it, leaves
//! the wait for the disk to `LateSync`, which syncs and checkpoints once both
//! are unlocked. Only the first commit after a checkpoint emptied the log still
//! syncs its header there.
//!
//! In debug builds, `write_order` watches every connection opened through
//! `Registry::at` and reports a thread that, without the turn, begins or uses
//! a write while holding this mutex or locks this mutex inside a write.

#[cfg(debug_assertions)]
pub(super) mod write_order;

#[cfg(debug_assertions)]
use std::cell::RefCell;
use std::{
    cell::Cell,
    collections::BTreeMap,
    marker::PhantomData,
    ops::{Deref, DerefMut},
    panic::Location,
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, LockResult, Mutex, MutexGuard, OnceLock, PoisonError, TryLockError, Weak,
        atomic::{AtomicBool, AtomicPtr, AtomicU64, AtomicUsize, Ordering, fence},
    },
    thread::{self, Thread},
    time::{Duration, Instant},
};

/// How long one hold may keep another thread waiting before the daemon is
/// declared wedged. Ordinary holds last microseconds; the longest deliberate
/// one waits three seconds for a terminal to finish archiving.
pub(crate) const STALL_LIMIT: Duration = Duration::from_secs(120);

/// Contended waits at or above this duration emit a diagnostic warning naming
/// the lock, waiting call site, and current holder site.
const SLOW_WAIT_THRESHOLD: Duration = Duration::from_millis(50);

/// Strict partial order for daemon leaf locks acquired inside or beside
/// [`HostMutex`]. In debug builds, acquiring [`HostMutex`] while holding any
/// [`LeafMutex`] or acquiring a [`LeafMutex`] whose rank is `<=` an already-held
/// leaf lock panics immediately with both lock names and call sites.
pub(crate) mod rank {
    /// Outer presentation maps (`SharedChatPresentation`, `SharedPresentation`).
    pub(crate) const PRESENTATION: u8 = 10;
    /// Per-chat presentation and session state (`ChatStream`).
    pub(crate) const CHAT_STREAM: u8 = 20;
    /// Notification, model, and mobile watcher delivery registry (`SharedWatchers`).
    pub(crate) const WATCHERS: u8 = 30;
    /// Held follow-up tracking (`SharedHeldFollowups`).
    pub(crate) const HELD_FOLLOWUPS: u8 = 40;
    /// Per-connection client standing (`SharedClientStanding`).
    pub(crate) const CLIENT_STANDING: u8 = 45;
    /// Standalone leaf locks that never nest into another host or leaf lock.
    pub(crate) const LEAF: u8 = 50;
}

/// Snapshot of acquisition and contended wait-time telemetry for one lock (or
/// lock family, such as per-chat `"chat_stream"` locks aggregated together).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LockContention {
    pub(crate) name: &'static str,
    pub(crate) acquisitions: u64,
    pub(crate) contended_acquisitions: u64,
    pub(crate) total_wait_us: u64,
    pub(crate) max_wait_us: u64,
}

/// A nonzero identity for the calling thread, never reused within the process.
fn current_thread() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    thread_local! {
        static TOKEN: u64 = NEXT.fetch_add(1, Ordering::Relaxed);
    }
    TOKEN.with(|token| *token)
}

/// A database's turn to write while holding the host mutex, or to lock the
/// host inside a write transaction; see the module's lock order. One per
/// database file, shared by every connection to it.
///
/// A thread may take its turn again while it holds it, so a write that
/// already took one can call others that take it themselves. The turn is
/// given back when the last of its takes is dropped, in any order.
#[derive(Default)]
pub(crate) struct WriteTurn {
    holder: Mutex<Holder>,
    free: Condvar,
    /// Threads waiting for the turn, so a test can tell when one blocks.
    #[cfg(test)]
    waiting: AtomicUsize,
}

/// Who holds a [`WriteTurn`], and how many of their takes are outstanding.
#[derive(Default)]
struct Holder {
    /// The holder's [`current_thread`], or zero when the turn is free.
    thread: u64,
    takes: u32,
}

#[cfg(debug_assertions)]
#[derive(Clone, Copy)]
struct HeldLeaf {
    slot: u64,
    name: &'static str,
    rank: u8,
    site: &'static Location<'static>,
}

thread_local! {
    /// How many write turns the calling thread holds.
    #[cfg(debug_assertions)]
    static TURNS: Cell<u32> = const { Cell::new(0) };
    /// Where the host hold the calling thread is inside was taken.
    static HELD: Cell<Option<&'static Location<'static>>> = const { Cell::new(None) };
    /// Leaf mutexes currently held by the calling thread, for debug lock-order
    /// verification.
    #[cfg(debug_assertions)]
    static HELD_LEAVES: RefCell<Vec<HeldLeaf>> = const { RefCell::new(Vec::new()) };
}

impl WriteTurn {
    /// The turn shared by every connection to the database at `path`.
    pub(crate) fn for_database(path: &Path) -> Arc<Self> {
        static TURNS_BY_FILE: Mutex<BTreeMap<PathBuf, Weak<WriteTurn>>> =
            Mutex::new(BTreeMap::new());
        let file = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
        let mut turns = TURNS_BY_FILE.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(turn) = turns.get(&file).and_then(Weak::upgrade) {
            return turn;
        }
        turns.retain(|_, turn| turn.strong_count() != 0);
        let turn = Arc::new(Self::default());
        turns.insert(file, Arc::downgrade(&turn));
        turn
    }

    /// Takes the turn, waiting up to `wait` for another thread to give it
    /// back.
    ///
    /// A holder that keeps it longer is treated like a writer that keeps
    /// SQLite's write lock: the caller goes on without the turn, as it did
    /// before turns existed, and pays at most the busy timeout. Taken after
    /// the host mutex, the turn is out of order, since its holder may be
    /// waiting for the host; then it is taken only if free, and never waited
    /// for.
    #[track_caller]
    pub(crate) fn take(self: &Arc<Self>, wait: Duration) -> TakenTurn {
        let thread = current_thread();
        let mut holder = self.holder.lock().unwrap_or_else(PoisonError::into_inner);
        if holder.thread != thread {
            if let Some(host) = HELD.get() {
                let violation = format!(
                    "the write turn was taken at {} after the host mutex, taken at {host}; take \
                     the turn first",
                    Location::caller()
                );
                #[cfg(debug_assertions)]
                write_order::report(violation.clone());
                if holder.thread != 0 {
                    // Debug builds report the order itself above; here a
                    // release build learns the inversion also cost the turn.
                    tracing::warn!("{violation}; another thread holds it, so writing without it");
                    return TakenTurn::without();
                }
            } else if holder.thread != 0 {
                #[cfg(test)]
                self.waiting.fetch_add(1, Ordering::Relaxed);
                let (guard, waited) = self
                    .free
                    .wait_timeout_while(holder, wait, |holder| holder.thread != 0)
                    .unwrap_or_else(PoisonError::into_inner);
                #[cfg(test)]
                self.waiting.fetch_sub(1, Ordering::Relaxed);
                holder = guard;
                if waited.timed_out() {
                    tracing::warn!(
                        site = %Location::caller(),
                        "another thread kept the registry's write turn past the busy timeout; \
                         writing without it"
                    );
                    return TakenTurn::without();
                }
            }
            holder.thread = thread;
        }
        holder.takes += 1;
        drop(holder);
        #[cfg(debug_assertions)]
        TURNS.set(TURNS.get() + 1);
        TakenTurn {
            turn: Some(Arc::clone(self)),
            _thread: PhantomData,
        }
    }

    /// How many threads are waiting for the turn.
    #[cfg(test)]
    pub(crate) fn waiting(&self) -> usize {
        self.waiting.load(Ordering::Relaxed)
    }
}

/// Whether the calling thread holds a write turn.
#[cfg(debug_assertions)]
fn holds_turn() -> bool {
    TURNS.get() != 0
}

/// Gives the write turn back when dropped.
#[must_use = "the turn is given back when this is dropped"]
pub(crate) struct TakenTurn {
    /// The turn taken, or `None` when the caller went on without it.
    turn: Option<Arc<WriteTurn>>,
    /// Released on the thread that took it, whose count it is in.
    _thread: PhantomData<*const ()>,
}

impl TakenTurn {
    /// Lets the caller go on without the turn.
    fn without() -> Self {
        Self {
            turn: None,
            _thread: PhantomData,
        }
    }
}

impl Drop for TakenTurn {
    fn drop(&mut self) {
        let Some(turn) = &self.turn else {
            return;
        };
        #[cfg(debug_assertions)]
        TURNS.set(TURNS.get() - 1);
        let mut holder = turn.holder.lock().unwrap_or_else(PoisonError::into_inner);
        holder.takes -= 1;
        if holder.takes == 0 {
            holder.thread = 0;
            drop(holder);
            turn.free.notify_one();
        }
    }
}

/// Shared stall-watch and wait-time contention counters for a single mutex.
struct WatchSlot {
    /// Monotonic process-unique identity for this slot, avoiding pointer-reuse ABA.
    id: u64,
    name: &'static str,
    /// The holder's [`current_thread`], or zero outside the published hold.
    owner: AtomicU64,
    /// Counts acquisitions, so a watcher can tell one long hold from many
    /// short ones.
    acquisitions: AtomicU64,
    /// Acquisitions that hit `WouldBlock` and had to wait for another holder.
    contended_acquisitions: AtomicU64,
    /// Cumulative microseconds spent waiting on contended acquisitions.
    total_wait_us: AtomicU64,
    /// Worst single contended wait observed in microseconds.
    max_wait_us: AtomicU64,
    /// Where the newest acquisition was requested, for stall and slow-wait reports.
    site: AtomicPtr<Location<'static>>,
    /// Contended callers that have yet to acquire the mutex.
    waiters: AtomicUsize,
}

impl WatchSlot {
    fn new(name: &'static str) -> Self {
        static NEXT_SLOT_ID: AtomicU64 = AtomicU64::new(1);
        Self {
            id: NEXT_SLOT_ID.fetch_add(1, Ordering::Relaxed),
            name,
            owner: AtomicU64::new(0),
            acquisitions: AtomicU64::new(0),
            contended_acquisitions: AtomicU64::new(0),
            total_wait_us: AtomicU64::new(0),
            max_wait_us: AtomicU64::new(0),
            site: AtomicPtr::new(std::ptr::null_mut()),
            waiters: AtomicUsize::new(0),
        }
    }

    fn publish_acquisition(&self, thread: u64, caller: &'static Location<'static>) {
        self.site
            .store(std::ptr::from_ref(caller).cast_mut(), Ordering::Relaxed);
        self.acquisitions.fetch_add(1, Ordering::Release);
        self.owner.store(thread, Ordering::Release);
    }

    /// The acquisition currently holding the lock, if any.
    fn held(&self) -> Option<u64> {
        // Read the count on both sides of the owner with Acquire ordering, so
        // `site()` is visible and a release + re-acquisition in between is not
        // mistaken for one continuous hold.
        let before = self.acquisitions.load(Ordering::Acquire);
        let held = self.owner.load(Ordering::Acquire) != 0;
        (held && self.acquisitions.load(Ordering::Relaxed) == before).then_some(before)
    }

    /// Where the newest acquisition was requested.
    fn site(&self) -> Option<&'static Location<'static>> {
        // SAFETY: the pointer is null or was stored from `Location::caller`,
        // which is valid for the whole program.
        unsafe { self.site.load(Ordering::Relaxed).as_ref() }
    }

    fn record_wait(&self, waited: Duration, caller: &'static Location<'static>) {
        let waited_us = u64::try_from(waited.as_micros()).unwrap_or(u64::MAX);
        self.contended_acquisitions.fetch_add(1, Ordering::Relaxed);
        self.total_wait_us.fetch_add(waited_us, Ordering::Relaxed);
        self.max_wait_us.fetch_max(waited_us, Ordering::Relaxed);
        if waited >= SLOW_WAIT_THRESHOLD {
            tracing::warn!(
                lock = self.name,
                waited_ms = waited.as_millis() as u64,
                caller = %caller,
                holder = %self.site().map_or_else(|| "unknown".into(), ToString::to_string),
                "contended daemon lock wait exceeded threshold"
            );
        }
    }

    fn snapshot(&self) -> LockContention {
        LockContention {
            name: self.name,
            acquisitions: self.acquisitions.load(Ordering::Relaxed),
            contended_acquisitions: self.contended_acquisitions.load(Ordering::Relaxed),
            total_wait_us: self.total_wait_us.load(Ordering::Relaxed),
            max_wait_us: self.max_wait_us.load(Ordering::Relaxed),
        }
    }
}

fn fold_contention(by_name: &mut BTreeMap<&'static str, LockContention>, stats: LockContention) {
    by_name
        .entry(stats.name)
        .and_modify(|agg| {
            agg.acquisitions = agg.acquisitions.saturating_add(stats.acquisitions);
            agg.contended_acquisitions = agg
                .contended_acquisitions
                .saturating_add(stats.contended_acquisitions);
            agg.total_wait_us = agg.total_wait_us.saturating_add(stats.total_wait_us);
            agg.max_wait_us = agg.max_wait_us.max(stats.max_wait_us);
        })
        .or_insert(stats);
}

#[derive(Default)]
struct WatchSetInner {
    slots: Vec<Weak<WatchSlot>>,
    /// Lifetime contention counters folded from dropped leaf locks (such as
    /// closed per-chat `ChatStream`s) so shutdown diagnostics retain them.
    retired: BTreeMap<&'static str, LockContention>,
}

/// Per-host registry of [`LeafMutex`] slots monitored by the host's single
/// `cagentsd-stall-watch` thread and aggregated by `HostLock::lock_contention_snapshot`.
#[derive(Default)]
pub(crate) struct LeafWatchSet {
    inner: Mutex<WatchSetInner>,
    watcher: OnceLock<Thread>,
}

impl LeafWatchSet {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    fn register(&self, slot: &Arc<WatchSlot>) {
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        if inner.slots.len() >= 64 {
            inner.slots.retain(|entry| entry.strong_count() != 0);
        }
        inner.slots.push(Arc::downgrade(slot));
    }

    fn retire(&self, slot: &Arc<WatchSlot>) {
        let stats = slot.snapshot();
        let target = Arc::as_ptr(slot);
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        inner
            .slots
            .retain(|entry| entry.strong_count() != 0 && !std::ptr::eq(entry.as_ptr(), target));
        if stats.acquisitions != 0 || stats.contended_acquisitions != 0 {
            fold_contention(&mut inner.retired, stats);
        }
    }

    fn notify_waiter(&self) {
        if let Some(watcher) = self.watcher.get() {
            watcher.unpark();
        }
    }

    fn attach_watcher(&self, watcher: Thread) {
        let _ = self.watcher.set(watcher.clone());
        fence(Ordering::SeqCst);
        let has_waiter = self
            .inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .slots
            .iter()
            .filter_map(Weak::upgrade)
            .any(|slot| slot.waiters.load(Ordering::SeqCst) != 0);
        if has_waiter {
            watcher.unpark();
        }
    }

    fn live_slots(&self) -> Vec<Arc<WatchSlot>> {
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let mut live = Vec::with_capacity(inner.slots.len());
        inner.slots.retain(|entry| match entry.upgrade() {
            Some(slot) => {
                live.push(slot);
                true
            }
            None => false,
        });
        live
    }

    /// Aggregated contention counters for every live and retired leaf lock
    /// registered in this host, grouped by lock name.
    pub(crate) fn contention_snapshot(&self) -> Vec<LockContention> {
        let (live, mut by_name) = {
            let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
            let mut live = Vec::with_capacity(inner.slots.len());
            inner.slots.retain(|entry| match entry.upgrade() {
                Some(slot) => {
                    live.push(slot);
                    true
                }
                None => false,
            });
            (live, inner.retired.clone())
        };
        for slot in live {
            fold_contention(&mut by_name, slot.snapshot());
        }
        by_name.into_values().collect()
    }
}

/// Instrumented leaf mutex for daemon subsystems split out of [`HostState`].
///
/// Enforces self-deadlock detection in all builds, strict rank ordering
/// (`HostMutex` -> lower rank -> higher rank) in debug builds, contended wait
/// telemetry, and shared 120s stall-watchdog coverage through [`LeafWatchSet`].
pub(crate) struct LeafMutex<T> {
    inner: Mutex<T>,
    #[cfg(debug_assertions)]
    rank: u8,
    slot: Arc<WatchSlot>,
    watch: OnceLock<Arc<LeafWatchSet>>,
}

impl<T> LeafMutex<T> {
    pub(crate) fn new(
        name: &'static str,
        #[cfg_attr(not(debug_assertions), expect(unused_variables))] rank: u8,
        value: T,
    ) -> Self {
        Self {
            inner: Mutex::new(value),
            #[cfg(debug_assertions)]
            rank,
            slot: Arc::new(WatchSlot::new(name)),
            watch: OnceLock::new(),
        }
    }

    pub(crate) fn watched(
        name: &'static str,
        rank: u8,
        watch: Arc<LeafWatchSet>,
        value: T,
    ) -> Self {
        let mutex = Self::new(name, rank, value);
        mutex.attach_watch(watch);
        mutex
    }

    /// Registers this leaf mutex with a host's [`LeafWatchSet`] so its waits
    /// wake the host's stall watchdog and appear in contention snapshots.
    pub(crate) fn attach_watch(&self, watch: Arc<LeafWatchSet>) {
        if self.watch.set(Arc::clone(&watch)).is_ok() {
            watch.register(&self.slot);
            fence(Ordering::SeqCst);
            if self.slot.waiters.load(Ordering::SeqCst) != 0 {
                watch.notify_waiter();
            }
        }
    }

    #[track_caller]
    pub(crate) fn lock(&self) -> LeafGuard<'_, T> {
        let caller = Location::caller();
        let thread = current_thread();
        assert!(
            self.slot.owner.load(Ordering::Relaxed) != thread,
            "leaf mutex '{}' was locked again at {caller} by the thread that already holds it \
             (held at {})",
            self.slot.name,
            self.slot
                .site()
                .map_or_else(|| "unknown".into(), ToString::to_string),
        );
        #[cfg(debug_assertions)]
        {
            let rank = self.rank;
            let name = self.slot.name;
            HELD_LEAVES.with(|held| {
                if let Some(outer) = held.borrow().last().copied() {
                    assert!(
                        outer.rank < rank,
                        "lock order violation: attempting to lock leaf mutex '{name}' (rank \
                         {rank}) at {caller} while holding '{}' (rank {}) acquired at {}",
                        outer.name,
                        outer.rank,
                        outer.site,
                    );
                }
            });
        }
        let mut waited = None;
        let guard = match self.inner.try_lock() {
            Ok(guard) => guard,
            Err(TryLockError::Poisoned(poisoned)) => self.recover(poisoned),
            Err(TryLockError::WouldBlock) => {
                let _waiting = self.register_waiter();
                let start = Instant::now();
                let guard = self
                    .inner
                    .lock()
                    .unwrap_or_else(|poisoned| self.recover(poisoned));
                waited = Some(start.elapsed());
                guard
            }
        };
        if let Some(waited) = waited {
            // Capture previous holder site before publishing the new caller.
            self.slot.record_wait(waited, caller);
        }
        self.slot.publish_acquisition(thread, caller);
        #[cfg(debug_assertions)]
        let slot_id = self.slot.id;
        #[cfg(debug_assertions)]
        HELD_LEAVES.with(|held| {
            held.borrow_mut().push(HeldLeaf {
                slot: slot_id,
                name: self.slot.name,
                rank: self.rank,
                site: caller,
            });
        });
        LeafGuard {
            guard,
            owner: &self.slot.owner,
            #[cfg(debug_assertions)]
            slot_id,
        }
    }

    fn recover<'a>(&'a self, poisoned: PoisonError<MutexGuard<'a, T>>) -> MutexGuard<'a, T> {
        let guard = poisoned.into_inner();
        self.inner.clear_poison();
        tracing::error!(
            lock = self.slot.name,
            holder = %self.slot.site().map_or_else(|| "unknown".into(), ToString::to_string),
            "a thread panicked while holding a daemon leaf mutex; continuing with the state it left"
        );
        guard
    }

    fn register_waiter(&self) -> Waiting<'_> {
        if self.slot.waiters.fetch_add(1, Ordering::SeqCst) == 0 {
            fence(Ordering::SeqCst);
            if let Some(watch) = self.watch.get() {
                watch.notify_waiter();
            }
        }
        Waiting(&self.slot.waiters)
    }

    #[cfg(test)]
    pub(crate) fn contention(&self) -> LockContention {
        self.slot.snapshot()
    }
}

impl<T> Drop for LeafMutex<T> {
    fn drop(&mut self) {
        if let Some(watch) = self.watch.get() {
            watch.retire(&self.slot);
        }
    }
}

pub(crate) struct LeafGuard<'a, T> {
    guard: MutexGuard<'a, T>,
    owner: &'a AtomicU64,
    #[cfg(debug_assertions)]
    slot_id: u64,
}

impl<T> Deref for LeafGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.guard
    }
}

impl<T> DerefMut for LeafGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        &mut self.guard
    }
}

impl<T> Drop for LeafGuard<'_, T> {
    fn drop(&mut self) {
        self.owner.store(0, Ordering::Relaxed);
        #[cfg(debug_assertions)]
        HELD_LEAVES.with(|held| {
            let mut stack = held.borrow_mut();
            if let Some(pos) = stack.iter().rposition(|entry| entry.slot == self.slot_id) {
                stack.remove(pos);
            }
        });
    }
}

/// A plain mutex that says who kept whom waiting, like the locks above, for
/// one held while the disk is. It has neither their order nor their watch.
pub(crate) struct TimedMutex<T> {
    inner: Mutex<T>,
    slot: WatchSlot,
}

impl<T> TimedMutex<T> {
    pub(crate) fn new(name: &'static str, value: T) -> Self {
        Self {
            inner: Mutex::new(value),
            slot: WatchSlot::new(name),
        }
    }

    pub(crate) fn contention(&self) -> LockContention {
        self.slot.snapshot()
    }

    /// As [`Mutex::get_mut`].
    #[cfg(target_os = "linux")]
    pub(crate) fn get_mut(&mut self) -> LockResult<&mut T> {
        self.inner.get_mut()
    }

    /// As [`Mutex::into_inner`].
    #[cfg(test)]
    pub(crate) fn into_inner(self) -> LockResult<T> {
        self.inner.into_inner()
    }

    /// As [`Mutex::lock`].
    #[track_caller]
    pub(crate) fn lock(&self) -> LockResult<MutexGuard<'_, T>> {
        let caller = Location::caller();
        let guard = match self.inner.try_lock() {
            Ok(guard) => Ok(guard),
            Err(TryLockError::Poisoned(poisoned)) => Err(poisoned),
            Err(TryLockError::WouldBlock) => {
                let start = Instant::now();
                let guard = self.inner.lock();
                // Before this caller takes the holder's place in the slot.
                self.slot.record_wait(start.elapsed(), caller);
                guard
            }
        };
        self.slot.publish_acquisition(current_thread(), caller);
        guard
    }

    /// As [`Mutex::try_lock`].
    #[track_caller]
    pub(crate) fn try_lock(&self) -> std::sync::TryLockResult<MutexGuard<'_, T>> {
        let guard = self.inner.try_lock()?;
        self.slot
            .publish_acquisition(current_thread(), Location::caller());
        Ok(guard)
    }
}

pub(crate) struct HostMutex<T> {
    inner: Mutex<T>,
    slot: WatchSlot,
    watcher: OnceLock<Thread>,
}

impl<T> HostMutex<T> {
    pub(crate) fn new(value: T) -> Self {
        Self {
            inner: Mutex::new(value),
            slot: WatchSlot::new("host_state"),
            watcher: OnceLock::new(),
        }
    }

    /// Locks the host, recovering the state from a holder that panicked.
    ///
    /// The result is always `Ok`; it keeps the shape of [`Mutex::lock`] for
    /// its callers.
    ///
    /// # Panics
    ///
    /// When the calling thread already holds the lock, which would otherwise
    /// block it, and every other user of the host behind it, forever; or in
    /// debug builds when the calling thread currently holds a [`LeafMutex`].
    #[track_caller]
    pub(crate) fn lock(&self) -> LockResult<HostGuard<'_, T>> {
        let caller = Location::caller();
        let thread = current_thread();
        assert!(
            self.slot.owner.load(Ordering::Relaxed) != thread,
            "the host mutex was locked again by the thread that holds it; a callback reached \
             the host from inside a host operation"
        );
        #[cfg(debug_assertions)]
        HELD_LEAVES.with(|held| {
            if let Some(leaf) = held.borrow().last().copied() {
                panic!(
                    "lock order violation: attempting to lock HostMutex at {caller} while holding \
                     leaf mutex '{}' (rank {}) acquired at {}",
                    leaf.name, leaf.rank, leaf.site
                );
            }
        });
        let guard = match self.inner.try_lock() {
            Ok(guard) => guard,
            Err(TryLockError::Poisoned(poisoned)) => self.recover(poisoned),
            Err(TryLockError::WouldBlock) => {
                let _waiting = self.register_waiter();
                let start = Instant::now();
                let guard = self
                    .inner
                    .lock()
                    .unwrap_or_else(|poisoned| self.recover(poisoned));
                self.slot.record_wait(start.elapsed(), caller);
                guard
            }
        };
        Ok(self.acquired(guard, thread, caller))
    }

    /// Try to read host state while holding a lock that host work may need.
    /// Leave acquisition to foreground callers that are already waiting.
    #[track_caller]
    pub(crate) fn try_lock(&self) -> Option<HostGuard<'_, T>> {
        let caller = Location::caller();
        let guard = match self.inner.try_lock() {
            Ok(guard) => guard,
            Err(TryLockError::Poisoned(poisoned)) => self.recover(poisoned),
            Err(TryLockError::WouldBlock) => return None,
        };
        if self.slot.waiters.load(Ordering::Acquire) != 0 {
            return None;
        }
        Some(self.acquired(guard, current_thread(), caller))
    }

    pub(crate) fn contention(&self) -> LockContention {
        self.slot.snapshot()
    }

    /// Takes over from a holder that panicked. Its state may be half-updated,
    /// but stopping every client for it would be worse; say where it was taken.
    /// The flag is cleared so each panic is reported once.
    fn recover<'a>(&'a self, poisoned: PoisonError<MutexGuard<'a, T>>) -> MutexGuard<'a, T> {
        let guard = poisoned.into_inner();
        self.inner.clear_poison();
        tracing::error!(
            holder = %self.slot.site().map_or_else(|| "unknown".into(), ToString::to_string),
            "a thread panicked while holding the host mutex; continuing with the state it left"
        );
        guard
    }

    fn acquired<'a>(
        &'a self,
        guard: MutexGuard<'a, T>,
        thread: u64,
        caller: &'static Location<'static>,
    ) -> HostGuard<'a, T> {
        self.slot.publish_acquisition(thread, caller);
        let outer = HELD.replace(Some(caller));
        #[cfg(debug_assertions)]
        write_order::acquired(caller);
        HostGuard {
            outer,
            guard,
            owner: &self.slot.owner,
        }
    }

    fn register_waiter(&self) -> Waiting<'_> {
        if self.slot.waiters.fetch_add(1, Ordering::SeqCst) == 0 {
            fence(Ordering::SeqCst);
            if let Some(watcher) = self.watcher.get() {
                watcher.unpark();
            }
        }
        Waiting(&self.slot.waiters)
    }

    /// The acquisition currently holding the lock, if any.
    fn held(&self) -> Option<u64> {
        self.slot.held()
    }

    /// Where the newest acquisition was requested.
    fn site(&self) -> Option<&'static Location<'static>> {
        self.slot.site()
    }
}

impl<T: Send + 'static> HostMutex<T> {
    /// Aborts the process when one hold on the host mutex or any watched leaf
    /// lock keeps a waiter blocked for `limit`.
    ///
    /// The watcher sleeps until a thread first has to wait for a watched lock
    /// and samples only while there are waiters. Dropping the returned guard
    /// stops it.
    pub(crate) fn watch_with_leaves(
        self: &Arc<Self>,
        leaves: Option<Arc<LeafWatchSet>>,
        limit: Duration,
    ) -> std::io::Result<StallWatch> {
        self.watch_with(leaves, limit, |stall| {
            // The trace of the stall is written by another thread, which the
            // abort outruns, and holds no lock name. Keep the reason first.
            crate::diagnostics::record_lock_stall(stall.lock, stall.holder);
            std::process::abort()
        })
    }

    fn watch_with(
        self: &Arc<Self>,
        leaves: Option<Arc<LeafWatchSet>>,
        limit: Duration,
        stalled: impl FnOnce(Stall) + Send + 'static,
    ) -> std::io::Result<StallWatch> {
        let host = Arc::downgrade(self);
        let leaves_for_thread = leaves.clone();
        let stopped = Arc::new(AtomicBool::new(false));
        let stop = Arc::clone(&stopped);
        let watcher = thread::Builder::new()
            .name("cagentsd-stall-watch".into())
            .spawn(move || {
                let park = |timeout| match timeout {
                    Some(interval) => thread::park_timeout(interval),
                    None => thread::park(),
                };
                if let Some(stall) =
                    watch_for_stall(&host, leaves_for_thread.as_deref(), limit, &stop, park)
                {
                    tracing::error!(
                        limit_seconds = limit.as_secs(),
                        lock = stall.lock,
                        holder = %stall.holder.map_or_else(|| "unknown".into(), ToString::to_string),
                        "a daemon mutex has been held without release while another thread \
                         waits; aborting so the next daemon can adopt the hosted sessions"
                    );
                    stalled(stall);
                }
            })?;
        let _ = self.watcher.set(watcher.thread().clone());
        // Pair this fence/load with waiter registration. Earlier waiters are
        // seen here, and later waiters see the published watcher.
        fence(Ordering::SeqCst);
        if self.slot.waiters.load(Ordering::SeqCst) != 0 {
            watcher.thread().unpark();
        }
        if let Some(leaves) = leaves {
            leaves.attach_watcher(watcher.thread().clone());
        }
        Ok(StallWatch {
            stopped,
            watcher: watcher.thread().clone(),
        })
    }
}

/// How many times one hold must be observed before it counts as a stall.
const STALL_SAMPLES: u32 = 8;

/// A hold that outlasted the watcher's limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Stall {
    lock: &'static str,
    /// Where the holder took the lock.
    holder: Option<&'static Location<'static>>,
}

/// Per-lock suspect progress tracked by [`watch_for_stall`].
struct Suspect {
    acquisition: u64,
    first_seen: Instant,
    last_sample: Instant,
    samples: u32,
}

impl Suspect {
    fn new(acquisition: u64, now: Instant) -> Self {
        Self {
            acquisition,
            first_seen: now,
            last_sample: now,
            samples: 0,
        }
    }

    /// Advances the sample counter only once at least `sample_spacing` has
    /// elapsed since the previous counted sample, so early wakeups from
    /// unrelated locks cannot consume the suspend/freezer guard samples.
    fn observe(&mut self, now: Instant, limit: Duration, sample_spacing: Duration) -> bool {
        if now.saturating_duration_since(self.last_sample) >= sample_spacing {
            self.samples += 1;
            self.last_sample = now;
        }
        // Elapsed time alone would also condemn a daemon that was itself
        // stopped for the limit, by a debugger or a freezer.
        now.saturating_duration_since(self.first_seen) >= limit && self.samples >= STALL_SAMPLES
    }
}

/// Returns the stall once a single hold on `host` or any leaf
/// lock in `leaves` has outlasted `limit`, and `None` when the watch is stopped
/// or its mutex is gone.
fn watch_for_stall<T>(
    host: &Weak<HostMutex<T>>,
    leaves: Option<&LeafWatchSet>,
    limit: Duration,
    stopped: &AtomicBool,
    mut park: impl FnMut(Option<Duration>),
) -> Option<Stall> {
    let sample_spacing = limit / STALL_SAMPLES;
    let interval = sample_spacing.max(Duration::from_millis(1));
    let mut host_suspect: Option<Suspect> = None;
    let mut leaf_suspects: BTreeMap<u64, Suspect> = BTreeMap::new();
    loop {
        if stopped.load(Ordering::Acquire) {
            return None;
        }
        let now = Instant::now();
        let mutex = host.upgrade()?;
        let host_waiting = mutex.slot.waiters.load(Ordering::Acquire) != 0;
        let held = if host_waiting { mutex.held() } else { None };
        match (held, &mut host_suspect) {
            (Some(acquisition), Some(suspect)) if acquisition == suspect.acquisition => {
                if suspect.observe(now, limit, sample_spacing) {
                    return Some(Stall {
                        lock: mutex.slot.name,
                        holder: mutex.site(),
                    });
                }
            }
            (Some(acquisition), _) => host_suspect = Some(Suspect::new(acquisition, now)),
            (None, _) => host_suspect = None,
        }
        drop(mutex);

        let mut leaf_waiting = false;
        if let Some(leaves) = leaves {
            let live = leaves.live_slots();
            let mut active_ids = Vec::new();
            for slot in &live {
                let waiting = slot.waiters.load(Ordering::Acquire) != 0;
                if !waiting {
                    continue;
                }
                leaf_waiting = true;
                active_ids.push(slot.id);
                let held = slot.held();
                match (held, leaf_suspects.get_mut(&slot.id)) {
                    (Some(acquisition), Some(suspect)) if acquisition == suspect.acquisition => {
                        if suspect.observe(now, limit, sample_spacing) {
                            return Some(Stall {
                                lock: slot.name,
                                holder: slot.site(),
                            });
                        }
                    }
                    (Some(acquisition), _) => {
                        leaf_suspects.insert(slot.id, Suspect::new(acquisition, now));
                    }
                    (None, _) => {
                        leaf_suspects.remove(&slot.id);
                    }
                }
            }
            leaf_suspects.retain(|id, _| active_ids.contains(id));
        }

        // Ownership is published after locking and cleared before unlocking.
        // A waiter can still be blocked when there is no owner to sample.
        park((host_waiting || leaf_waiting).then_some(interval));
    }
}

struct Waiting<'a>(&'a AtomicUsize);

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Stops its stall watcher when dropped.
pub(crate) struct StallWatch {
    stopped: Arc<AtomicBool>,
    watcher: Thread,
}

impl Drop for StallWatch {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Release);
        self.watcher.unpark();
    }
}

pub(crate) struct HostGuard<'a, T> {
    /// The hold this thread had before this one, restored on release.
    outer: Option<&'static Location<'static>>,
    guard: MutexGuard<'a, T>,
    owner: &'a AtomicU64,
}

impl<T> Deref for HostGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.guard
    }
}

impl<T> DerefMut for HostGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        &mut self.guard
    }
}

impl<T> Drop for HostGuard<'_, T> {
    fn drop(&mut self) {
        // Runs before the inner guard unlocks, so the next holder's identity
        // is never overwritten.
        self.owner.store(0, Ordering::Relaxed);
        HELD.set(self.outer);
        #[cfg(debug_assertions)]
        write_order::released();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use super::*;

    #[test]
    fn background_reads_leave_the_lock_for_registered_waiters() {
        let host = HostMutex::new(());
        let waiting = host.register_waiter();
        assert!(host.try_lock().is_none());
        drop(waiting);
        assert!(host.try_lock().is_some());
    }

    #[test]
    fn relocking_on_the_holding_thread_panics_and_leaves_the_host_usable() {
        let host = Arc::new(HostMutex::new(0_u32));
        let reentrant = Arc::clone(&host);
        let outcome = thread::spawn(move || {
            let _held = reentrant.lock().unwrap();
            let _ = reentrant.lock();
        })
        .join();
        assert!(outcome.is_err());
        assert!(host.inner.is_poisoned());

        *host.lock().unwrap() += 1;
        // Recovery is reported once, not on every later acquisition.
        assert!(!host.inner.is_poisoned());
        assert_eq!(*host.lock().unwrap(), 1);
    }

    #[test]
    fn a_hold_that_outlasts_the_limit_while_another_thread_waits_is_reported() {
        let host = Arc::new(HostMutex::new(()));
        let (stalled, reported) = mpsc::channel();
        let _watch = host
            .watch_with(None, Duration::from_millis(80), move |_| {
                let _ = stalled.send(());
            })
            .unwrap();

        let held = host.lock().unwrap();
        let waiter = {
            let host = Arc::clone(&host);
            thread::spawn(move || drop(host.lock()))
        };
        reported.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(host.slot.waiters.load(Ordering::Relaxed), 1);
        drop(held);
        waiter.join().unwrap();
        assert_eq!(host.slot.waiters.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn a_waiter_registered_before_the_watcher_starts_is_reported() {
        let host = Arc::new(HostMutex::new(()));
        let _held = host.lock().unwrap();
        let _waiting = host.register_waiter();
        let (stalled, reported) = mpsc::channel();
        let _watch = host
            .watch_with(None, Duration::from_millis(80), move |_| {
                let _ = stalled.send(());
            })
            .unwrap();

        reported.recv_timeout(Duration::from_secs(5)).unwrap();
    }

    #[test]
    fn a_waiter_keeps_the_watcher_sampling_across_owner_publication() {
        let host = Arc::new(HostMutex::new(()));
        // Hold the real mutex at the boundary before its owner is published.
        let _held = host.inner.lock().unwrap();
        let _waiting = host.register_waiter();
        let mut samples = 0;

        let report = watch_for_stall(
            &Arc::downgrade(&host),
            None,
            Duration::ZERO,
            &AtomicBool::new(false),
            |timeout| {
                assert!(timeout.is_some(), "an existing waiter needs another sample");
                if samples == 0 {
                    host.slot.acquisitions.fetch_add(1, Ordering::Relaxed);
                    host.slot.owner.store(current_thread(), Ordering::Relaxed);
                }
                samples += 1;
                assert!(samples <= STALL_SAMPLES + 1, "the hold should be reported");
            },
        );

        assert_eq!(samples, STALL_SAMPLES + 1);
        assert!(report.is_some());
    }

    #[test]
    fn the_watcher_parks_indefinitely_when_the_last_waiter_leaves() {
        let host = Arc::new(HostMutex::new(()));
        let _held = host.lock().unwrap();
        let mut waiting = Some(host.register_waiter());
        let stopped = AtomicBool::new(false);

        let report = watch_for_stall(
            &Arc::downgrade(&host),
            None,
            Duration::ZERO,
            &stopped,
            |timeout| {
                if let Some(waiting) = waiting.take() {
                    assert!(timeout.is_some());
                    drop(waiting);
                } else {
                    assert!(timeout.is_none());
                    stopped.store(true, Ordering::Release);
                }
            },
        );

        assert_eq!(report, None);
    }

    #[test]
    fn contended_but_moving_holds_are_not_a_stall() {
        let host = Arc::new(HostMutex::new(0_u64));
        let (stalled, reported) = mpsc::channel();
        let _watch = host
            .watch_with(None, Duration::from_secs(2), move |_| {
                let _ = stalled.send(());
            })
            .unwrap();

        // Far longer than the limit in total, far shorter per hold.
        let deadline = Instant::now() + Duration::from_secs(3);
        let workers = (0..4)
            .map(|_| {
                let host = Arc::clone(&host);
                thread::spawn(move || {
                    while Instant::now() < deadline {
                        let mut count = host.lock().unwrap();
                        *count += 1;
                        thread::sleep(Duration::from_millis(1));
                    }
                })
            })
            .collect::<Vec<_>>();
        for worker in workers {
            worker.join().unwrap();
        }
        assert!(reported.try_recv().is_err());
    }

    #[test]
    fn leaf_mutex_self_deadlock_panics_and_recovers() {
        let leaf = Arc::new(LeafMutex::new("test_leaf", rank::LEAF, 0_u32));
        let reentrant = Arc::clone(&leaf);
        let outcome = thread::spawn(move || {
            let _held = reentrant.lock();
            let _ = reentrant.lock();
        })
        .join();
        assert!(outcome.is_err());
        assert!(leaf.inner.is_poisoned());

        *leaf.lock() += 1;
        assert!(!leaf.inner.is_poisoned());
        assert_eq!(*leaf.lock(), 1);
    }

    #[cfg(debug_assertions)]
    #[test]
    fn leaf_mutex_enforces_lock_order_against_host_and_lower_ranks() {
        let host = Arc::new(HostMutex::new(()));
        let outer = Arc::new(LeafMutex::new("outer_pres", rank::PRESENTATION, ()));
        let inner = Arc::new(LeafMutex::new("inner_stream", rank::CHAT_STREAM, ()));
        let watchers = Arc::new(LeafMutex::new("watchers", rank::WATCHERS, ()));

        // Valid strict order succeeds: HostMutex -> PRESENTATION -> CHAT_STREAM -> WATCHERS.
        {
            let _h = host.lock().unwrap();
            let _o = outer.lock();
            let _i = inner.lock();
            let _w = watchers.lock();
        }

        // Acquiring HostMutex while holding a LeafMutex must panic.
        let (h2, i2) = (Arc::clone(&host), Arc::clone(&inner));
        assert!(
            thread::spawn(move || {
                let _held = i2.lock();
                let _ = h2.lock();
            })
            .join()
            .is_err()
        );

        // Acquiring a lower-ranked LeafMutex while holding a higher-ranked one must panic.
        let (o2, w2) = (Arc::clone(&outer), Arc::clone(&watchers));
        assert!(
            thread::spawn(move || {
                let _held = w2.lock();
                let _ = o2.lock();
            })
            .join()
            .is_err()
        );

        // Acquiring an equal-ranked LeafMutex while holding one of the same rank must panic.
        let sibling = Arc::new(LeafMutex::new("sibling_stream", rank::CHAT_STREAM, ()));
        let i3 = Arc::clone(&inner);
        assert!(
            thread::spawn(move || {
                let _held = i3.lock();
                let _ = sibling.lock();
            })
            .join()
            .is_err()
        );
    }

    #[test]
    fn leaf_mutex_stall_triggers_shared_host_watchdog() {
        let host = Arc::new(HostMutex::new(()));
        let leaves = LeafWatchSet::new();
        let leaf = Arc::new(LeafMutex::watched(
            "chat_stream",
            rank::CHAT_STREAM,
            Arc::clone(&leaves),
            (),
        ));
        let (stalled, reported) = mpsc::channel();
        let _watch = host
            .watch_with(Some(leaves), Duration::from_millis(80), move |_| {
                let _ = stalled.send(());
            })
            .unwrap();

        let held = leaf.lock();
        let waiter = {
            let leaf = Arc::clone(&leaf);
            thread::spawn(move || drop(leaf.lock()))
        };
        reported.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(leaf.slot.waiters.load(Ordering::Relaxed), 1);
        drop(held);
        waiter.join().unwrap();
        assert_eq!(leaf.slot.waiters.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn contended_lock_waits_are_recorded_in_contention_snapshot() {
        let leaves = LeafWatchSet::new();
        let leaf = Arc::new(LeafMutex::watched(
            "chat_stream",
            rank::CHAT_STREAM,
            Arc::clone(&leaves),
            0_u32,
        ));
        let host = Arc::new(HostMutex::new(0_u32));

        // Contend on the leaf lock.
        let held = leaf.lock();
        let waiter = {
            let leaf = Arc::clone(&leaf);
            thread::spawn(move || {
                *leaf.lock() += 1;
            })
        };
        thread::sleep(Duration::from_millis(15));
        drop(held);
        waiter.join().unwrap();

        // Contend on the host mutex.
        let held = host.lock().unwrap();
        let waiter = {
            let host = Arc::clone(&host);
            thread::spawn(move || {
                *host.lock().unwrap() += 1;
            })
        };
        thread::sleep(Duration::from_millis(15));
        drop(held);
        waiter.join().unwrap();

        let host_stats = host.contention();
        assert_eq!(host_stats.name, "host_state");
        assert!(host_stats.acquisitions >= 2);
        assert!(host_stats.contended_acquisitions >= 1);
        assert!(host_stats.total_wait_us > 0);
        assert!(host_stats.max_wait_us > 0);

        let leaf_stats = leaf.contention();
        assert_eq!(leaf_stats.name, "chat_stream");
        assert!(leaf_stats.acquisitions >= 2);
        assert!(leaf_stats.contended_acquisitions >= 1);
        assert!(leaf_stats.total_wait_us > 0);

        let snapshot = leaves.contention_snapshot();
        assert_eq!(snapshot.len(), 1);
        assert_eq!(snapshot[0], leaf_stats);

        // Dropping the leaf lock preserves its lifetime telemetry in the set.
        drop(leaf);
        let after_drop = leaves.contention_snapshot();
        assert_eq!(after_drop, vec![leaf_stats]);
    }

    #[test]
    fn early_cross_lock_wakeups_do_not_consume_stall_samples() {
        let start = Instant::now();
        let limit = Duration::from_secs(120);
        let spacing = limit / STALL_SAMPLES;
        let mut suspect = Suspect::new(1, start);
        // 20 rapid polls within 1ms (e.g., woken by unrelated leaf locks) must
        // not advance `samples` past 0.
        for _ in 0..20 {
            assert!(!suspect.observe(start + Duration::from_millis(1), limit, spacing));
        }
        assert_eq!(suspect.samples, 0);
        // A single jump past `limit` (e.g., laptop suspend/resume) still counts
        // as only 1 sample, never aborting prematurely.
        assert!(!suspect.observe(start + limit + Duration::from_secs(5), limit, spacing));
        assert_eq!(suspect.samples, 1);
    }
}
