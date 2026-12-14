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
//! In debug builds, `write_order` watches every connection opened through
//! `Registry::at` and reports a thread that, without the turn, begins or uses
//! a write while holding this mutex or locks this mutex inside a write.

#[cfg(debug_assertions)]
pub(super) mod write_order;

use std::{
    cell::Cell,
    collections::BTreeMap,
    marker::PhantomData,
    ops::{Deref, DerefMut},
    panic::Location,
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, LockResult, Mutex, MutexGuard, OnceLock, PoisonError, TryLockError, Weak,
        atomic::{AtomicBool, AtomicPtr, AtomicU64, AtomicUsize, Ordering},
    },
    thread::{self, Thread},
    time::{Duration, Instant},
};

/// How long one hold may keep another thread waiting before the daemon is
/// declared wedged. Ordinary holds last microseconds; the longest deliberate
/// one waits three seconds for a terminal to finish archiving.
pub(crate) const STALL_LIMIT: Duration = Duration::from_secs(120);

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

thread_local! {
    /// How many write turns the calling thread holds.
    #[cfg(debug_assertions)]
    static TURNS: Cell<u32> = const { Cell::new(0) };
    /// Where the host hold the calling thread is inside was taken.
    static HELD: Cell<Option<&'static Location<'static>>> = const { Cell::new(None) };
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

pub(crate) struct HostMutex<T> {
    inner: Mutex<T>,
    /// The holder's [`current_thread`], or zero outside the published hold.
    owner: AtomicU64,
    /// Counts acquisitions, so a watcher can tell one long hold from many
    /// short ones.
    acquisitions: AtomicU64,
    /// Where the newest acquisition was requested, for the stall report.
    site: AtomicPtr<Location<'static>>,
    /// Contended callers that have yet to acquire the mutex. The watcher
    /// parks indefinitely at zero and is woken by the first registration.
    waiters: AtomicUsize,
    watcher: OnceLock<Thread>,
}

impl<T> HostMutex<T> {
    pub(crate) fn new(value: T) -> Self {
        Self {
            inner: Mutex::new(value),
            owner: AtomicU64::new(0),
            acquisitions: AtomicU64::new(0),
            site: AtomicPtr::new(std::ptr::null_mut()),
            waiters: AtomicUsize::new(0),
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
    /// block it, and every other user of the host behind it, forever.
    #[track_caller]
    pub(crate) fn lock(&self) -> LockResult<HostGuard<'_, T>> {
        let thread = current_thread();
        assert!(
            self.owner.load(Ordering::Relaxed) != thread,
            "the host mutex was locked again by the thread that holds it; a callback reached \
             the host from inside a host operation"
        );
        let guard = match self.inner.try_lock() {
            Ok(guard) => guard,
            Err(TryLockError::Poisoned(poisoned)) => self.recover(poisoned),
            Err(TryLockError::WouldBlock) => {
                let _waiting = self.register_waiter();
                self.inner
                    .lock()
                    .unwrap_or_else(|poisoned| self.recover(poisoned))
            }
        };
        Ok(self.acquired(guard, thread))
    }

    /// Try to read host state while holding a lock that host work may need.
    /// Leave acquisition to foreground callers that are already waiting.
    #[track_caller]
    pub(crate) fn try_lock(&self) -> Option<HostGuard<'_, T>> {
        let guard = match self.inner.try_lock() {
            Ok(guard) => guard,
            Err(TryLockError::Poisoned(poisoned)) => self.recover(poisoned),
            Err(TryLockError::WouldBlock) => return None,
        };
        if self.waiters.load(Ordering::Acquire) != 0 {
            return None;
        }
        Some(self.acquired(guard, current_thread()))
    }

    /// Takes over from a holder that panicked. Its state may be half-updated,
    /// but stopping every client for it would be worse; say where it was taken.
    /// The flag is cleared so each panic is reported once.
    fn recover<'a>(&'a self, poisoned: PoisonError<MutexGuard<'a, T>>) -> MutexGuard<'a, T> {
        let guard = poisoned.into_inner();
        self.inner.clear_poison();
        tracing::error!(
            holder = %self.site().map_or_else(|| "unknown".into(), ToString::to_string),
            "a thread panicked while holding the host mutex; continuing with the state it left"
        );
        guard
    }

    #[track_caller]
    fn acquired<'a>(&'a self, guard: MutexGuard<'a, T>, thread: u64) -> HostGuard<'a, T> {
        self.site.store(
            std::ptr::from_ref(Location::caller()).cast_mut(),
            Ordering::Relaxed,
        );
        self.acquisitions.fetch_add(1, Ordering::Relaxed);
        self.owner.store(thread, Ordering::Relaxed);
        let outer = HELD.replace(Some(Location::caller()));
        #[cfg(debug_assertions)]
        write_order::acquired(Location::caller());
        HostGuard {
            outer,
            guard,
            owner: &self.owner,
        }
    }

    fn register_waiter(&self) -> Waiting<'_> {
        if self.waiters.fetch_add(1, Ordering::AcqRel) == 0
            && let Some(watcher) = self.watcher.get()
        {
            watcher.unpark();
        }
        Waiting(&self.waiters)
    }

    /// The acquisition currently holding the lock, if any.
    fn held(&self) -> Option<u64> {
        // Read the count on both sides of the owner, so a release and a new
        // acquisition in between are not mistaken for one continuous hold.
        let before = self.acquisitions.load(Ordering::Relaxed);
        let held = self.owner.load(Ordering::Relaxed) != 0;
        (held && self.acquisitions.load(Ordering::Relaxed) == before).then_some(before)
    }

    /// Where the newest acquisition was requested.
    fn site(&self) -> Option<&'static Location<'static>> {
        // SAFETY: the pointer is null or was stored from `Location::caller`,
        // which is valid for the whole program.
        unsafe { self.site.load(Ordering::Relaxed).as_ref() }
    }
}

impl<T: Send + 'static> HostMutex<T> {
    /// Aborts the process when one hold keeps a waiter blocked for `limit`.
    ///
    /// The watcher sleeps until a thread first has to wait for the lock and
    /// samples only while there are waiters. Dropping the returned guard stops it.
    pub(crate) fn watch(self: &Arc<Self>, limit: Duration) -> std::io::Result<StallWatch> {
        self.watch_with(limit, || std::process::abort())
    }

    fn watch_with(
        self: &Arc<Self>,
        limit: Duration,
        stalled: impl FnOnce() + Send + 'static,
    ) -> std::io::Result<StallWatch> {
        let host = Arc::downgrade(self);
        let stopped = Arc::new(AtomicBool::new(false));
        let stop = Arc::clone(&stopped);
        let watcher = thread::Builder::new()
            .name("cagentsd-stall-watch".into())
            .spawn(move || {
                let park = |timeout| match timeout {
                    Some(interval) => thread::park_timeout(interval),
                    None => thread::park(),
                };
                if let Some(holder) = watch_for_stall(&host, limit, &stop, park) {
                    tracing::error!(
                        limit_seconds = limit.as_secs(),
                        %holder,
                        "the host mutex has been held without release while another thread \
                         waits; aborting so the next daemon can adopt the hosted sessions"
                    );
                    stalled();
                }
            })?;
        let _ = self.watcher.set(watcher.thread().clone());
        // Pair this read-modify-write with registration. Earlier waiters are
        // counted here, and later waiters see the published watcher.
        if self.waiters.fetch_add(0, Ordering::AcqRel) != 0 {
            watcher.thread().unpark();
        }
        Ok(StallWatch {
            stopped,
            watcher: watcher.thread().clone(),
        })
    }
}

/// How many times one hold must be observed before it counts as a stall.
const STALL_SAMPLES: u32 = 8;

/// Returns where the lock was taken once a single hold has outlasted `limit`,
/// and `None` when the watch is stopped or its mutex is gone.
fn watch_for_stall<T>(
    host: &Weak<HostMutex<T>>,
    limit: Duration,
    stopped: &AtomicBool,
    mut park: impl FnMut(Option<Duration>),
) -> Option<String> {
    let interval = (limit / STALL_SAMPLES).max(Duration::from_millis(1));
    // The suspected acquisition, when it was first seen, and how often since.
    let mut suspect: Option<(u64, Instant, u32)> = None;
    loop {
        if stopped.load(Ordering::Acquire) {
            return None;
        }
        let mutex = host.upgrade()?;
        let waiting = mutex.waiters.load(Ordering::Acquire) != 0;
        let held = if waiting { mutex.held() } else { None };
        match (held, &mut suspect) {
            (Some(acquisition), Some((suspected, since, samples))) if acquisition == *suspected => {
                *samples += 1;
                // Elapsed time alone would also condemn a daemon that was
                // itself stopped for the limit, by a debugger or a freezer.
                if since.elapsed() >= limit && *samples >= STALL_SAMPLES {
                    return Some(
                        mutex
                            .site()
                            .map_or_else(|| "unknown".into(), ToString::to_string),
                    );
                }
            }
            (Some(acquisition), _) => suspect = Some((acquisition, Instant::now(), 0)),
            (None, _) => suspect = None,
        }
        drop(mutex);
        // Ownership is published after locking and cleared before unlocking.
        // A waiter can still be blocked when there is no owner to sample.
        park(waiting.then_some(interval));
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
            .watch_with(Duration::from_millis(80), move || {
                let _ = stalled.send(());
            })
            .unwrap();

        let held = host.lock().unwrap();
        let waiter = {
            let host = Arc::clone(&host);
            thread::spawn(move || drop(host.lock()))
        };
        reported.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(host.waiters.load(Ordering::Relaxed), 1);
        drop(held);
        waiter.join().unwrap();
        assert_eq!(host.waiters.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn a_waiter_registered_before_the_watcher_starts_is_reported() {
        let host = Arc::new(HostMutex::new(()));
        let _held = host.lock().unwrap();
        let _waiting = host.register_waiter();
        let (stalled, reported) = mpsc::channel();
        let _watch = host
            .watch_with(Duration::from_millis(80), move || {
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
            Duration::ZERO,
            &AtomicBool::new(false),
            |timeout| {
                assert!(timeout.is_some(), "an existing waiter needs another sample");
                if samples == 0 {
                    host.acquisitions.fetch_add(1, Ordering::Relaxed);
                    host.owner.store(current_thread(), Ordering::Relaxed);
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
            .watch_with(Duration::from_secs(2), move || {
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
}
