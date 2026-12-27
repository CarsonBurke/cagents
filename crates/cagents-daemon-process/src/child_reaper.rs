//! Exact children preserved for a successor remain children of this daemon.
//! Reserve before spawning, then transfer the original Child and its existing
//! pin here if the holder is relinquished. One event-driven worker retains
//! them until exit; it neither signals them nor reaps any unrelated child.
use std::{
    io,
    os::fd::AsRawFd,
    process::Child,
    sync::{Arc, Condvar, Mutex, OnceLock},
    thread::{self, JoinHandle},
};

pub use cagents::pinned_process::PinnedChild;

#[cfg(any(test, feature = "test-support"))]
pub use test_service::TestService;

const CAPACITY: usize = 4096;
static SERVICE: ServiceInitializer = ServiceInitializer::new();

/// Only a successfully started service is process-owned. Transient startup
/// failure refuses this admission without poisoning later attempts. An already
/// installed service keeps its own failure/custody policy; it is never replaced.
struct ServiceInitializer {
    owner: OnceLock<Arc<Service>>,
    // Monotonic even when no service has ever started.
    initialize: Mutex<bool>,
}
impl ServiceInitializer {
    const fn new() -> Self {
        Self {
            owner: OnceLock::new(),
            initialize: Mutex::new(false),
        }
    }
    fn get(&self) -> Option<&Arc<Service>> {
        self.owner.get()
    }
    fn get_or_start(
        &self,
        start: impl FnOnce() -> io::Result<Arc<Service>>,
    ) -> io::Result<Arc<Service>> {
        if let Some(service) = self.get() {
            return Ok(service.clone());
        }
        let closed = self.initialize.lock().unwrap_or_else(|p| p.into_inner());
        if *closed {
            return Err(io::Error::other(
                "Exact-child spawn admission is closed for daemon exit",
            ));
        }
        if let Some(service) = self.get() {
            return Ok(service.clone());
        }
        let service = start()?;
        // The sole setter is serialized. In particular, a failed factory
        // installs nothing and cannot race a second successful worker start.
        assert!(self.owner.set(service.clone()).is_ok());
        Ok(service)
    }

    fn begin_exit_drain(&self) -> ExitDrain {
        // Serialize closure with the sole installer, including its first-start
        // path. A closed, never-initialized service cannot later mint a credit.
        let mut closed = self.initialize.lock().unwrap_or_else(|p| p.into_inner());
        *closed = true;
        let service = self.get().cloned();
        if let Some(service) = &service {
            service.close_admission();
        }
        ExitDrain { service }
    }
}

/// Ordinary-exit permit. Existing original-child owners keep their credits and
/// may still publish late custody; only new spawn admission is closed. Dropping
/// or cloning this observer never reopens admission or discards an owner.
#[derive(Clone)]
pub struct ExitDrain {
    service: Option<Arc<Service>>,
}

pub fn begin_exit_drain() -> ExitDrain {
    SERVICE.begin_exit_drain()
}

impl ExitDrain {
    pub fn try_seal_absence(&self) -> bool {
        let Some(service) = &self.service else {
            return true;
        };
        let mut state = service.state.lock().unwrap_or_else(|p| p.into_inner());
        if state.can_seal_exit() {
            state.exit_sealed = true;
        }
        state.exit_sealed
    }

    pub fn pending_description(&self) -> String {
        let Some(service) = &self.service else {
            return "Exact-child spawn admission closed; no service ownership".into();
        };
        let state = service.state.lock().unwrap_or_else(|p| p.into_inner());
        let outstanding = state.entries.len() - state.free.len();
        let retained = state.entries.iter().flatten().count();
        let suspended = state
            .entries
            .iter()
            .flatten()
            .filter(|e| e.suspended)
            .count();
        let quarantined = state.quarantined.iter().flatten().count();
        format!(
            "Waiting for {outstanding} exact-child ownership ticket(s): {retained} retained, {quarantined} quarantined, {suspended} suspended{}",
            state
                .failure
                .as_ref()
                .map(|e| format!("; {e}"))
                .unwrap_or_default()
        )
    }

    /// Read BEFORE checking absence. Used only if the host listener is unusable;
    /// normal drain progress uses the existing daemon wake/listener path.
    pub fn progress_epoch(&self) -> u64 {
        self.service.as_ref().map_or(0, |service| {
            service
                .state
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .progress_epoch
        })
    }

    /// Lost-wake safe: a settlement between the caller's absence check and this
    /// wait changes the epoch under the SAME mutex. No retry timer or new worker.
    pub fn wait_for_progress(&self, observed: u64) {
        let Some(service) = &self.service else {
            return;
        };
        let mut state = service.state.lock().unwrap_or_else(|p| p.into_inner());
        while state.progress_epoch == observed && state.free.len() != state.entries.len() {
            state = service
                .progress
                .wait(state)
                .unwrap_or_else(|p| p.into_inner());
        }
    }
}

/// A spawn-time credit. Hold this alongside the original Child until normal
/// reaping or transfer. Dropping an unused reservation returns its credit.
pub struct Reservation {
    service: Arc<Service>,
    slot: Option<usize>,
    ticket: u64,
}
impl std::fmt::Debug for Reservation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChildReaperReservation")
            .field("slot", &self.slot)
            .field("ticket", &self.ticket)
            .finish_non_exhaustive()
    }
}

pub fn reserve() -> io::Result<Reservation> {
    let service =
        SERVICE.get_or_start(|| Service::start(CAPACITY).map(|(service, _worker)| service))?;
    service.reserve()
}

/// The daemon's lifecycle retries every RETENTION_RETRY while an entry is
/// suspended, using only retained original ownership; it never opens a new
/// pin by a remembered numeric PID.
#[derive(Debug, PartialEq, Eq)]
pub struct RetryReport {
    pub rearmed: usize,
    pub retained: usize,
}
pub fn retry_preserved() -> io::Result<RetryReport> {
    match SERVICE.get() {
        None => Ok(RetryReport {
            rearmed: 0,
            retained: 0,
        }),
        Some(service) => service.retry_preserved(),
    }
}

pub fn has_suspended_custody() -> bool {
    SERVICE
        .get()
        .is_some_and(|service| service.has_suspended_custody())
}

/// Pending spawn credits and retained original children are ownership even
/// before a helper publishes its registry record. Empty-daemon cleanup must
/// not discard them just because filesystem discovery found no helper.
pub fn has_outstanding_ownership() -> bool {
    match SERVICE.get() {
        Some(service) => service.has_outstanding_ownership(),
        // Initialization failure cannot have handed out a spawn credit.
        None => false,
    }
}

/// Preserved originals can outlive their former terminal record. This excludes
/// ordinary caller-held spawn reservations, which remain covered by the normal
/// terminal inventory and its explicit shutdown confirmation contract.
pub fn has_retained_ownership() -> bool {
    match SERVICE.get() {
        Some(service) => service.has_retained_ownership(),
        None => false,
    }
}

/// Report only retained ownership faults. This observes an existing service;
/// healthy preservation and initialization failures with no children are not
/// shutdown errors, and this query never initializes, retries or waits.
pub fn retained_custody_error() -> Option<String> {
    match SERVICE.get() {
        Some(service) => service.retained_custody_error(),
        None => None,
    }
}

pub(crate) type RetainError = (io::Error, Child, PinnedChild, Reservation);
impl Reservation {
    /// Final cleanup may hold the original Child outside this service's map.
    /// Mark that ownership before publishing the handoff or cancelling the
    /// spawn reservation. Its preallocated slot stays fenced through rollback.
    pub fn quarantine(&self) {
        let slot = self.slot.expect("a live reservation owns one credit");
        let mut state = self.service.state.lock().unwrap_or_else(|p| p.into_inner());
        debug_assert!(state.quarantined[slot].is_none_or(|ticket| ticket == self.ticket));
        state.quarantined[slot] = Some(self.ticket);
        self.service.progress(&mut state);
    }

    /// Failure returns every ownership object intact. Insertion and wakeup are
    /// atomic to the worker: it cannot observe a transfer that is rolled back.
    pub fn retain(self, child: Child, pin: PinnedChild) -> Result<(), RetainError> {
        self.retain_with_exit_policy(child, pin, ExitPolicy::Required)
    }

    /// Only a registered terminal holder retained after unconfirmed ordinary
    /// shutdown may outlive this daemon without blocking its exit. Its recovery
    /// record remains authoritative; the reaper still owns the exact child.
    pub fn retain_recoverable(self, child: Child, pin: PinnedChild) -> Result<(), RetainError> {
        self.retain_with_exit_policy(child, pin, ExitPolicy::Recoverable)
    }

    /// Keep reaping a cancelled holder while the daemon runs. The caller must
    /// have closed its launch gate without ever granting it publication.
    pub fn retain_cancelled_before_grant(
        self,
        child: Child,
        pin: PinnedChild,
    ) -> Result<(), RetainError> {
        self.retain_with_exit_policy(child, pin, ExitPolicy::CancelledBeforeGrant)
    }

    fn retain_with_exit_policy(
        mut self,
        child: Child,
        pin: PinnedChild,
        exit_policy: ExitPolicy,
    ) -> Result<(), RetainError> {
        if let Err(error) = validate(&child, &pin) {
            return Err((error, child, pin, self));
        }
        let service = self.service.clone();
        let mut state = service.state.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(error) = state.failure.as_ref() {
            let error = io::Error::other(error.clone());
            drop(state);
            return Err((error, child, pin, self));
        }
        if state.stopping {
            drop(state);
            return Err((
                io::Error::other("Exact-child reaper is stopping"),
                child,
                pin,
                self,
            ));
        }
        let slot = self.slot.expect("a live reservation owns one credit");
        debug_assert!(state.entries[slot].is_none());
        state.entries[slot] = Some(Entry {
            child,
            pin: Some(pin),
            ticket: self.ticket,
            suspended: false,
            exit_policy,
            exit_announced: None,
        });
        if let Err(error) = service.wake() {
            let entry = state.entries[slot]
                .take()
                .expect("transfer remains private under its lock");
            drop(state);
            return Err((
                error,
                entry.child,
                entry.pin.expect("normal transfer retains a pin"),
                self,
            ));
        }
        if exit_policy == ExitPolicy::Recoverable && state.quarantined[slot] == Some(self.ticket) {
            // Only successful transfer into recoverable custody clears this
            // handoff quarantine. Every failed transfer returns it unchanged.
            state.quarantined[slot] = None;
        }
        self.slot = None;
        service.progress(&mut state);
        drop(state);
        if exit_policy != ExitPolicy::Required {
            cagents::daemon::wake();
        }
        Ok(())
    }

    /// Final-drop fallback when normal transfer or spawn-time pin capture
    /// fails. The existing credit guarantees storage without allocation or a
    /// successful wake. No pin in this suspended entry authorizes a wait or
    /// signal. Admission stops until this ownership fault is repaired;
    /// the original Child and credit remain owned even if the worker stopped.
    pub fn preserve_suspended(mut self, child: Child, pin: Option<PinnedChild>, reason: &str) {
        let service = self.service.clone();
        let mut state = service.state.lock().unwrap_or_else(|p| p.into_inner());
        let slot = self
            .slot
            .take()
            .expect("a live reservation owns one credit");
        debug_assert!(state.entries[slot].is_none());
        let pid = child.id();
        state.entries[slot] = Some(Entry {
            child,
            pin,
            ticket: self.ticket,
            suspended: true,
            exit_policy: ExitPolicy::Required,
            exit_announced: None,
        });
        if state.failure.is_none() {
            state.failure = Some(format!("Exact child {pid} remains suspended: {reason}"));
        }
        service.progress(&mut state);
        drop(state);
        cagents::daemon::wake();
        tracing::error!(pid, %reason, "Preserved original child and admission credit without reaping authority; new helper admission is unavailable");
    }
}
impl Drop for Reservation {
    fn drop(&mut self) {
        if let Some(slot) = self.slot.take() {
            let exit_ready = {
                let mut state = self.service.state.lock().unwrap_or_else(|p| p.into_inner());
                if state.quarantined[slot] == Some(self.ticket) {
                    state.quarantined[slot] = None;
                }
                state.free.push(slot);
                self.service.progress(&mut state);
                state.free.len() == state.entries.len() || state.can_seal_exit()
            };
            // No timer retries the idle census. Publish eligibility before
            // waking its owner, without borrowing the reaper's mutex.
            if exit_ready {
                cagents::daemon::wake();
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ExitPolicy {
    Required,
    Recoverable,
    CancelledBeforeGrant,
}

struct Entry {
    child: Child,
    pin: Option<PinnedChild>,
    ticket: u64,
    suspended: bool,
    exit_policy: ExitPolicy,
    /// When its pin first reported an exit that the child could not yet be
    /// reaped for; see [`EXIT_SETTLE`].
    exit_announced: Option<std::time::Instant>,
}

/// How long a child may stay unreapable after its pin reports its exit.
/// Darwin announces an exit while it tears the process down, a moment before
/// the child becomes a zombie that can be reaped; Linux makes the two one.
const EXIT_SETTLE: std::time::Duration = std::time::Duration::from_secs(1);

struct State {
    entries: Vec<Option<Entry>>,
    quarantined: Vec<Option<u64>>,
    free: Vec<usize>,
    next_ticket: u64,
    // Every suspended entry has a recorded fault until recovery rearms it.
    failure: Option<String>,
    fatal: bool,
    worker_alive: bool,
    stopping: bool,
    admission_closed: bool,
    exit_sealed: bool,
    progress_epoch: u64,
}
impl State {
    fn has_retained_ownership(&self) -> bool {
        self.entries
            .iter()
            .flatten()
            .any(|entry| entry.exit_policy != ExitPolicy::CancelledBeforeGrant)
            || self.quarantined.iter().any(Option::is_some)
    }

    fn can_seal_exit(&self) -> bool {
        if !self.admission_closed {
            return false;
        }
        let cancelled = self
            .entries
            .iter()
            .flatten()
            .filter(|entry| entry.exit_policy == ExitPolicy::CancelledBeforeGrant)
            .count();
        ExitReadiness {
            capacity: self.entries.len(),
            // These entries own only a pending wait. Keep their slots occupied
            // while serving, but ignore them when deciding to exit.
            free: self.free.len() + cancelled,
            failure: self.failure.is_some(),
            fatal: self.fatal,
            worker_alive: self.worker_alive,
            stopping: self.stopping,
            quarantined: self.quarantined.iter().any(Option::is_some),
        }
        .can_seal_exit(
            self.entries
                .iter()
                .flatten()
                .filter(|entry| entry.exit_policy != ExitPolicy::CancelledBeforeGrant)
                .map(|entry| ExitCustody {
                    recoverable: entry.exit_policy == ExitPolicy::Recoverable,
                    suspended: entry.suspended,
                    has_pin: entry.pin.is_some(),
                }),
        )
    }
}

#[derive(Clone, Copy)]
struct ExitCustody {
    recoverable: bool,
    suspended: bool,
    has_pin: bool,
}

struct ExitReadiness {
    capacity: usize,
    free: usize,
    failure: bool,
    fatal: bool,
    worker_alive: bool,
    stopping: bool,
    quarantined: bool,
}

impl ExitReadiness {
    fn can_seal_exit(self, entries: impl Iterator<Item = ExitCustody>) -> bool {
        let (retained, all_recoverable) = entries.fold((0, true), |(count, all), entry| {
            (
                count + 1,
                all && entry.recoverable && !entry.suspended && entry.has_pin,
            )
        });
        let absent = self.free == self.capacity && retained == 0;
        // A registered terminal holder whose cleanup could not be confirmed
        // remains the recoverable owner after daemon exit. Keep its original
        // Child and pin here until then, but do not wait indefinitely for a
        // successor to release it. Every outstanding credit must already have
        // transferred into this explicit category; unpublished, suspended or
        // otherwise faulted ownership cannot authorize exit.
        let recoverable = !self.failure
            && !self.fatal
            && self.worker_alive
            && !self.stopping
            && self.free + retained == self.capacity
            && all_recoverable;
        (absent || recoverable) && !self.quarantined
    }
}
struct Service {
    event: cagents::descriptor::Wake,
    state: Mutex<State>,
    progress: Condvar,
    #[cfg(any(test, feature = "test-support"))]
    fail_wake: std::sync::atomic::AtomicBool,
}
impl Service {
    fn progress(&self, state: &mut State) {
        state.progress_epoch = state.progress_epoch.wrapping_add(1);
        self.progress.notify_all();
    }

    fn close_admission(&self) {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        state.admission_closed = true;
        self.progress(&mut state);
    }

    fn has_outstanding_ownership(&self) -> bool {
        let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        state.free.len() != state.entries.len()
    }

    fn has_retained_ownership(&self) -> bool {
        let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        state.has_retained_ownership()
    }

    fn retained_custody_error(&self) -> Option<String> {
        let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if !state.has_retained_ownership() {
            return None;
        }
        let suspended = state.entries.iter().flatten().any(|entry| entry.suspended);
        if suspended || state.fatal || !state.worker_alive || state.failure.is_some() {
            Some(state.failure.clone().unwrap_or_else(|| {
                "Retained exact-child custody is suspended or its worker is unavailable".into()
            }))
        } else {
            None
        }
    }

    fn start(capacity: usize) -> io::Result<(Arc<Self>, JoinHandle<()>)> {
        if capacity == 0 || capacity > CAPACITY {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Invalid exact-child reaper capacity",
            ));
        }
        let mut entries = Vec::new();
        entries
            .try_reserve_exact(capacity)
            .map_err(io::Error::other)?;
        entries.resize_with(capacity, || None);
        let mut quarantined = Vec::new();
        quarantined
            .try_reserve_exact(capacity)
            .map_err(io::Error::other)?;
        quarantined.resize(capacity, None);
        let mut free = Vec::new();
        free.try_reserve_exact(capacity).map_err(io::Error::other)?;
        free.extend((0..capacity).rev());
        let service = Arc::new(Self {
            event: cagents::descriptor::wake()?,
            state: Mutex::new(State {
                entries,
                quarantined,
                free,
                next_ticket: 1,
                failure: None,
                fatal: false,
                worker_alive: true,
                stopping: false,
                admission_closed: false,
                exit_sealed: false,
                progress_epoch: 0,
            }),
            progress: Condvar::new(),
            #[cfg(any(test, feature = "test-support"))]
            fail_wake: std::sync::atomic::AtomicBool::new(false),
        });
        let owner = service.clone();
        let worker = thread::Builder::new()
            .name("cagentsd-child-reaper".into())
            .spawn(move || owner.run())?;
        Ok((service, worker))
    }
    fn reserve(self: &Arc<Self>) -> io::Result<Reservation> {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(error) = state.failure.as_ref() {
            return Err(io::Error::other(error.clone()));
        }
        if state.stopping {
            return Err(io::Error::other("Exact-child reaper is stopping"));
        }
        if state.admission_closed {
            return Err(io::Error::other(
                "Exact-child spawn admission is closed for daemon exit",
            ));
        }
        let ticket = state.next_ticket;
        let next = ticket
            .checked_add(1)
            .ok_or_else(|| io::Error::other("Exact-child reaper tickets exhausted"))?;
        let capacity = state.entries.len();
        let slot = state.free.pop().ok_or_else(|| io::Error::new(io::ErrorKind::WouldBlock,
            format!("Helper child ownership capacity is full ({capacity}/{capacity}); existing helpers were retained")))?;
        debug_assert!(state.quarantined[slot].is_none());
        state.next_ticket = next;
        Ok(Reservation {
            service: self.clone(),
            slot: Some(slot),
            ticket,
        })
    }
    fn has_suspended_custody(&self) -> bool {
        let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        state.failure.is_some()
            && state.worker_alive
            && !state.fatal
            && !state.stopping
            && state.entries.iter().flatten().any(|entry| entry.suspended)
    }

    fn retry_preserved(&self) -> io::Result<RetryReport> {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if state.stopping || state.fatal || !state.worker_alive {
            return Err(io::Error::other(state.failure.clone().unwrap_or_else(
                || "Exact-child reaper worker is unavailable".into(),
            )));
        }
        let mut rearmed = Vec::new();
        for (slot, entry) in state.entries.iter_mut().enumerate() {
            let Some(entry) = entry.as_mut().filter(|entry| entry.suspended) else {
                continue;
            };
            if entry
                .pin
                .as_ref()
                .is_some_and(|pin| validate(&entry.child, pin).is_ok())
            {
                entry.suspended = false;
                rearmed.push(slot);
            }
        }
        // As with retain, the worker cannot see a rearm that failed its wake.
        if !rearmed.is_empty()
            && let Err(error) = self.wake()
        {
            for slot in rearmed {
                state.entries[slot]
                    .as_mut()
                    .expect("retained under the state lock")
                    .suspended = true;
            }
            state.failure = Some(format!("Exact-child recovery wake failed: {error}"));
            self.progress(&mut state);
            drop(state);
            cagents::daemon::wake();
            return Err(error);
        }
        let retained = state
            .entries
            .iter()
            .flatten()
            .filter(|entry| entry.suspended)
            .count();
        if retained == 0 {
            state.failure = None;
        } else {
            state.failure = Some(format!(
                "{retained} original helper child owner(s) remain suspended without validated reaping authority"
            ));
        }
        self.progress(&mut state);
        drop(state);
        cagents::daemon::wake();
        Ok(RetryReport {
            rearmed: rearmed.len(),
            retained,
        })
    }

    fn wake(&self) -> io::Result<()> {
        #[cfg(any(test, feature = "test-support"))]
        if self.fail_wake.load(std::sync::atomic::Ordering::Acquire) {
            return Err(io::Error::other("injected exact-child wake failure"));
        }
        let value = 1_u64;
        loop {
            // SAFETY: eight readable bytes, written to the owned, nonblocking
            // notify end of the wake.
            let written = unsafe {
                libc::write(
                    self.event.notify.as_raw_fd(),
                    (&value as *const u64).cast(),
                    8,
                )
            };
            if written == 8 {
                return Ok(());
            }
            if written >= 0 {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "Incomplete exact-child wake",
                ));
            }
            let error = io::Error::last_os_error();
            match error.kind() {
                io::ErrorKind::Interrupted => continue,
                // Another wake is already pending; no ownership is lost.
                io::ErrorKind::WouldBlock => return Ok(()),
                _ => return Err(error),
            }
        }
    }
    /// Takes every pending wake: an eventfd's counter in one read, a pipe's
    /// coalesced notifications in as many reads as they fill.
    fn drain_wake(&self) -> io::Result<()> {
        let mut value = [0_u64; 8];
        loop {
            // SAFETY: the buffer is writable for its whole size, and the watch
            // end of the wake is owned and nonblocking.
            let read = unsafe {
                libc::read(
                    self.event.watch.as_raw_fd(),
                    value.as_mut_ptr().cast(),
                    std::mem::size_of_val(&value),
                )
            };
            if read > 0 && read % 8 == 0 {
                continue;
            }
            if read >= 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "Incomplete exact-child wake read",
                ));
            }
            let error = io::Error::last_os_error();
            match error.kind() {
                io::ErrorKind::Interrupted => continue,
                io::ErrorKind::WouldBlock => return Ok(()),
                _ => return Err(error),
            }
        }
    }
    fn fail(&self, error: impl ToString) {
        let error = error.to_string();
        tracing::error!(%error, "Exact-child reaping became unavailable; original children and admission credits remain owned");
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        state.failure = Some(error);
        state.fatal = true;
        state.worker_alive = false;
        self.progress(&mut state);
        drop(state);
        cagents::daemon::wake();
    }
    fn run(&self) {
        // Includes an unexpected worker panic: retained originals remain in
        // State, and explicit recovery cannot report a dead worker as armed.
        struct WorkerLifetime<'a>(&'a Service);
        impl Drop for WorkerLifetime<'_> {
            fn drop(&mut self) {
                let mut state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
                state.worker_alive = false;
                if !state.stopping {
                    state.fatal = true;
                    state
                        .failure
                        .get_or_insert_with(|| "Exact-child reaper worker stopped".into());
                }
                self.0.progress(&mut state);
                drop(state);
                cagents::daemon::wake();
            }
        }
        let _lifetime = WorkerLifetime(self);
        loop {
            let snapshot = {
                let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
                if state.stopping {
                    return;
                }
                state
                    .entries
                    .iter()
                    .enumerate()
                    .filter_map(|(slot, entry)| {
                        let entry = entry.as_ref().filter(|entry| !entry.suspended)?;
                        let readiness = entry.pin.as_ref()?.exit_readiness().as_raw_fd();
                        Some((slot, entry.ticket, readiness))
                    })
                    .collect::<Vec<_>>()
            };
            let mut poll = Vec::with_capacity(snapshot.len() + 1);
            poll.push(libc::pollfd {
                fd: self.event.watch.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
            poll.extend(snapshot.iter().map(|(_, _, fd)| libc::pollfd {
                fd: *fd,
                events: libc::POLLIN,
                revents: 0,
            }));
            // SAFETY: `poll` is an initialized, exclusively borrowed array of
            // `poll.len()` pollfds, and poll touches nothing else. A
            // descriptor whose entry left meanwhile can only report
            // readiness, which the ticket check below discards.
            let result = unsafe { libc::poll(poll.as_mut_ptr(), poll.len() as _, -1) };
            if result < 0 {
                let error = io::Error::last_os_error();
                if error.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                self.fail(error);
                return;
            }
            if poll[0].revents != 0
                && let Err(error) = self.drain_wake()
            {
                self.fail(error);
                return;
            }
            let mut settling = false;
            for ((slot, ticket, _), ready) in snapshot.iter().zip(&poll[1..]) {
                if ready.revents == 0 {
                    continue;
                }
                let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
                let Some(entry) = state.entries[*slot]
                    .as_mut()
                    .filter(|entry| entry.ticket == *ticket)
                else {
                    continue;
                };
                // Only this original Child is queried after its pin
                // became ready. No process-wide wait or numeric PID signal.
                let reaped = match entry.child.try_wait() {
                    Ok(Some(_)) => {
                        state.entries[*slot].take();
                        if state.quarantined[*slot] == Some(*ticket) {
                            state.quarantined[*slot] = None;
                        }
                        state.free.push(*slot);
                        true
                    }
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Ok(None)
                        if cfg!(target_os = "macos")
                            && entry
                                .exit_announced
                                .get_or_insert_with(std::time::Instant::now)
                                .elapsed()
                                < EXIT_SETTLE =>
                    {
                        settling = true;
                        continue;
                    }
                    result if entry.exit_policy == ExitPolicy::CancelledBeforeGrant => {
                        tracing::warn!(
                            pid = entry.child.id(),
                            ?result,
                            "could not reap a cancelled unpublished holder after exit readiness"
                        );
                        state.entries[*slot].take();
                        state.free.push(*slot);
                        true
                    }
                    result => {
                        entry.suspended = true;
                        let error = match result {
                            Ok(None) => {
                                "exit readiness did not confirm the exact child's exit".into()
                            }
                            Err(error) => format!("exact child could not be reaped: {error}"),
                            _ => unreachable!(),
                        };
                        state.failure = Some(error.clone());
                        tracing::error!(%error, "Retained exact child and its credit; no polling retry is armed");
                        false
                    }
                };
                let should_wake_daemon =
                    !reaped || state.free.len() == state.entries.len() || state.can_seal_exit();
                self.progress(&mut state);
                drop(state);
                if should_wake_daemon {
                    cagents::daemon::wake();
                }
            }
            if settling {
                // Its pin stays ready, so wait a moment rather than spin.
                thread::sleep(std::time::Duration::from_millis(1));
            }
        }
    }
}

/// A pin is taken from a child of this process, so the type proves it is a
/// child's pin; the pid proves it is this child's, which, unreaped, still
/// holds it.
fn validate(child: &Child, pin: &PinnedChild) -> io::Result<()> {
    if pin.pid() != child.id() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "The retained pin does not identify this exact Child",
        ));
    }
    Ok(())
}

#[cfg(any(test, feature = "test-support"))]
mod test_service {
    use super::*;
    use std::{
        sync::atomic::Ordering,
        time::{Duration, Instant},
    };

    pub struct TestService {
        pub(super) service: Arc<Service>,
        pub(super) worker: Option<JoinHandle<()>>,
    }
    impl TestService {
        pub fn new(capacity: usize) -> Self {
            let (service, worker) = Service::start(capacity).unwrap();
            Self {
                service,
                worker: Some(worker),
            }
        }
        pub fn free(&self) -> usize {
            self.service.state.lock().unwrap().free.len()
        }
        pub fn await_free(&self, expected: usize) {
            let deadline = Instant::now() + Duration::from_secs(5);
            while self.free() != expected {
                assert!(
                    Instant::now() < deadline,
                    "exact child was not reaped; credit remains retained"
                );
                thread::sleep(Duration::from_millis(2));
            }
        }
    }
    impl TestService {
        pub fn reserve(&self) -> io::Result<Reservation> {
            self.service.reserve()
        }
        pub fn begin_exit_drain(&self) -> ExitDrain {
            self.service.close_admission();
            ExitDrain {
                service: Some(self.service.clone()),
            }
        }
        pub fn fail_wake(&self, fail: bool) {
            self.service.fail_wake.store(fail, Ordering::Release);
        }
        pub fn is_suspended(&self, pid: u32) -> bool {
            self.service
                .state
                .lock()
                .unwrap()
                .entries
                .iter()
                .flatten()
                .any(|entry| entry.child.id() == pid && entry.suspended)
        }
        pub fn retry_preserved(&self) -> io::Result<RetryReport> {
            self.service.retry_preserved()
        }
        pub fn retained_custody_error(&self) -> Option<String> {
            self.service.retained_custody_error()
        }
        pub fn has_suspended_custody(&self) -> bool {
            self.service.has_suspended_custody()
        }
    }
    impl Drop for TestService {
        fn drop(&mut self) {
            self.service.fail_wake.store(false, Ordering::Release);
            self.service
                .state
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .stopping = true;
            let _ = self.service.wake();
            if let Some(worker) = self.worker.take() {
                let _ = worker.join();
            }
            let entries = self
                .service
                .state
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .entries
                .iter_mut()
                .filter_map(Option::take)
                .collect::<Vec<_>>();
            for mut entry in entries {
                // Test teardown alone may stop its own fixture child after a
                // failing assertion; production service never sends signals.
                // Suspended entries may contain an absent or untrusted fd.
                // Test teardown owns the original Child and may kill it here.
                if !entry.suspended {
                    let _ = entry.pin.as_ref().unwrap().signal(libc::SIGKILL);
                } else {
                    let _ = entry.child.kill();
                }
                let _ = entry.child.wait();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{process::Stdio, sync::atomic::Ordering, time::Duration};

    struct Probe {
        child: Option<Child>,
        pin: PinnedChild,
    }
    impl Probe {
        fn spawn(arguments: &[&str]) -> Self {
            let mut child = std::process::Command::new("/bin/sh")
                .args(arguments)
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            let pin = PinnedChild::of(&child).unwrap_or_else(|error| {
                let _ = child.kill();
                let _ = child.wait();
                panic!("fixture pin capture failed: {error}");
            });
            Self {
                child: Some(child),
                pin,
            }
        }
        fn take_with_pin(
            &mut self,
            pin: io::Result<PinnedChild>,
        ) -> io::Result<(Child, PinnedChild)> {
            // Descriptor duplication may fail. Keep the original Child in its
            // cleanup owner until every fallible preparation step succeeds.
            let pin = pin?;
            Ok((self.child.take().unwrap(), pin))
        }
        fn handoff(&mut self, reservation: Reservation) {
            let (child, pin) = self.take_with_pin(self.pin.try_clone()).unwrap();
            match reservation.retain(child, pin) {
                Ok(()) => {}
                Err((error, child, pin, reservation)) => {
                    self.child = Some(child);
                    drop(pin);
                    drop(reservation);
                    panic!("fixture child transfer failed: {error}");
                }
            }
        }
        fn signal(&self, signal: i32) {
            self.pin.signal(signal).unwrap();
        }
    }
    impl Drop for Probe {
        fn drop(&mut self) {
            // Only this fixture's pinned exact child is signalled, including
            // panic cleanup after the original Child moved into the service.
            let _ = self.pin.signal(libc::SIGKILL);
            if let Some(child) = self.child.as_mut() {
                let _ = child.wait();
            }
        }
    }

    /// Only new drain tests use this owner: successful natural EOF/reaping does
    /// not send a cleanup signal. A failing test still owns the exact pin.
    struct DrainChild {
        child: Option<Child>,
        stdin: Option<std::process::ChildStdin>,
        pin: PinnedChild,
        armed: bool,
    }
    impl DrainChild {
        fn spawn() -> Self {
            let mut child = std::process::Command::new("/bin/cat")
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            let pin = PinnedChild::of(&child).unwrap_or_else(|error| {
                let _ = child.kill();
                let _ = child.wait();
                panic!("fixture original pin capture failed: {error}");
            });
            let stdin = child.stdin.take();
            Self {
                child: Some(child),
                stdin,
                pin,
                armed: true,
            }
        }
        fn assert_original_reaped(&self) {
            assert_reaped(&self.pin);
        }
    }
    impl Drop for DrainChild {
        fn drop(&mut self) {
            if !self.armed {
                return;
            }
            self.stdin.take();
            if !self.pin.exited().unwrap_or(true) {
                // Failure-only cleanup by the original pin, never a
                // remembered PID. Normal test completion has already reaped.
                let _ = self.pin.signal(libc::SIGKILL);
            }
            if let Some(child) = self.child.as_mut() {
                let _ = child.wait();
            }
        }
    }

    /// WNOWAIT never consumes a status, and the pin cannot name a reused
    /// PID: ECHILD proves the exact original was already reaped.
    fn assert_reaped(pin: &PinnedChild) {
        let observed = pin.exit_status(libc::WEXITED | libc::WNOHANG | libc::WNOWAIT);
        assert_eq!(observed.unwrap_err().raw_os_error(), Some(libc::ECHILD));
    }

    fn recoverable_exit_readiness(capacity: usize) -> ExitReadiness {
        ExitReadiness {
            capacity,
            free: 0,
            failure: false,
            fatal: false,
            worker_alive: true,
            stopping: false,
            quarantined: false,
        }
    }

    const RECOVERABLE_CUSTODY: ExitCustody = ExitCustody {
        recoverable: true,
        suspended: false,
        has_pin: true,
    };

    #[test]
    fn exit_drain_recoverable_custody_still_blocks_with_failed_ownership() {
        assert!(recoverable_exit_readiness(2).can_seal_exit([RECOVERABLE_CUSTODY; 2].into_iter()));
        let failed = ExitCustody {
            recoverable: false,
            ..RECOVERABLE_CUSTODY
        };
        assert!(
            !recoverable_exit_readiness(2).can_seal_exit([RECOVERABLE_CUSTODY, failed].into_iter())
        );
        for fault in 0..4 {
            let mut state = recoverable_exit_readiness(2);
            match fault {
                0 => state.failure = true,
                1 => state.fatal = true,
                2 => state.worker_alive = false,
                3 => state.stopping = true,
                _ => unreachable!(),
            }
            assert!(
                !state.can_seal_exit([RECOVERABLE_CUSTODY; 2].into_iter()),
                "recoverable custody must not hide worker fault {fault}"
            );
        }
    }

    #[test]
    fn exit_drain_recoverable_custody_still_blocks_with_suspended_ownership() {
        let suspended = ExitCustody {
            suspended: true,
            ..RECOVERABLE_CUSTODY
        };
        assert!(
            !recoverable_exit_readiness(2)
                .can_seal_exit([RECOVERABLE_CUSTODY, suspended].into_iter())
        );
        let unvalidated = ExitCustody {
            has_pin: false,
            ..RECOVERABLE_CUSTODY
        };
        assert!(
            !recoverable_exit_readiness(2)
                .can_seal_exit([RECOVERABLE_CUSTODY, unvalidated].into_iter())
        );
    }

    #[test]
    fn exit_drain_recoverable_custody_still_blocks_with_quarantined_ownership() {
        let mut state = recoverable_exit_readiness(2);
        state.quarantined = true;
        assert!(!state.can_seal_exit([RECOVERABLE_CUSTODY; 2].into_iter()));
    }

    #[test]
    fn exit_drain_does_not_wait_for_a_holder_cancelled_before_grant() {
        let reaper = TestService::new(1);
        let reservation = reaper.reserve().unwrap();
        let mut holder = DrainChild::spawn();
        let drain = reaper.begin_exit_drain();
        assert!(!drain.try_seal_absence());

        reservation
            .retain_cancelled_before_grant(
                holder.child.take().unwrap(),
                holder.pin.try_clone().unwrap(),
            )
            .unwrap();
        assert!(!reaper.service.has_retained_ownership());
        assert!(drain.try_seal_absence());
        assert!(!holder.pin.exited().unwrap());

        drop(holder.stdin.take());
        reaper.await_free(1);
        holder.assert_original_reaped();
    }

    #[test]
    fn exit_drain_before_initialization_permanently_refuses_a_new_worker() {
        let initializer = ServiceInitializer::new();
        let drain = initializer.begin_exit_drain();
        assert!(drain.try_seal_absence());
        assert!(
            initializer
                .get_or_start(|| panic!("closed initializer must not start a worker"))
                .is_err()
        );
        drop(drain.clone());
        assert!(initializer.begin_exit_drain().try_seal_absence());
        assert!(
            initializer
                .get_or_start(|| panic!("dropping drain cannot reopen admission"))
                .is_err()
        );
    }

    #[test]
    fn exit_drain_serializes_with_inflight_first_initialization_and_fastpath_reserve() {
        use std::sync::mpsc;
        let initializer = ServiceInitializer::new();
        let (entered, entered_rx) = mpsc::channel();
        let (continue_start, continue_rx) = mpsc::channel();
        let (reaper, drain) = thread::scope(|scope| {
            let initializer_ref = &initializer;
            let startup = scope.spawn(move || {
                let mut cleanup = None;
                initializer_ref
                    .get_or_start(|| {
                        entered.send(()).unwrap();
                        continue_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                        let reaper = TestService::new(1);
                        let service = reaper.service.clone();
                        cleanup = Some(reaper);
                        Ok(service)
                    })
                    .unwrap();
                cleanup.unwrap()
            });
            entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            let closer = scope.spawn(|| initializer.begin_exit_drain());
            continue_start.send(()).unwrap();
            (startup.join().unwrap(), closer.join().unwrap())
        });
        assert!(drain.try_seal_absence());
        let installed = initializer
            .get_or_start(|| panic!("installed service is never replaced"))
            .unwrap();
        assert!(Arc::ptr_eq(&installed, &reaper.service));
        assert!(
            installed
                .reserve()
                .unwrap_err()
                .to_string()
                .contains("closed")
        );
        assert_eq!(reaper.free(), 1);
    }

    #[test]
    fn exit_drain_counts_unpublished_original_until_late_transfer_and_actual_reap() {
        use std::sync::mpsc;
        let reaper = TestService::new(1);
        let reservation = reaper.reserve().unwrap();
        let mut original = DrainChild::spawn();
        let pid = original.child.as_ref().unwrap().id();
        assert!(!reaper.service.has_retained_ownership());
        assert!(reaper.service.has_outstanding_ownership());
        let (publish, publish_rx) = mpsc::channel();
        let pin = original.pin.try_clone().unwrap();
        let mut late_original = DrainChild {
            child: original.child.take(),
            stdin: None,
            pin,
            armed: true,
        };
        let drain = thread::scope(|scope| {
            let late_owner = scope.spawn(move || -> io::Result<()> {
                if let Err(error) = publish_rx.recv_timeout(Duration::from_secs(5)) {
                    drop(late_original);
                    drop(reservation);
                    return Err(io::Error::other(error));
                }
                reservation.quarantine();
                let pin = match late_original.pin.try_clone() {
                    Ok(pin) => pin,
                    Err(error) => {
                        drop(late_original);
                        drop(reservation);
                        return Err(error);
                    }
                };
                let child = late_original.child.take().unwrap();
                match reservation.retain(child, pin) {
                    Ok(()) => {
                        // The reaper now owns the child; disarm the fixture's
                        // failure-only cleanup so its drop leaves it running.
                        late_original.armed = false;
                        drop(late_original);
                        Ok(())
                    }
                    Err((error, child, _, reservation)) => {
                        late_original.child = Some(child);
                        // Reap via the original cleanup owner before returning
                        // its credit, including assertion/channel failures.
                        drop(late_original);
                        drop(reservation);
                        Err(error)
                    }
                }
            });
            reaper.service.close_admission();
            let drain = ExitDrain {
                service: Some(reaper.service.clone()),
            };
            assert!(
                !drain.try_seal_absence(),
                "unpublished original credit must fence exit"
            );
            assert!(
                drain
                    .pending_description()
                    .contains("1 exact-child ownership")
            );
            assert!(reaper.reserve().is_err());
            publish.send(()).unwrap();
            late_owner
                .join()
                .unwrap()
                .expect("preexisting original must remain transferable after admission closure");
            drain
        });
        {
            let state = reaper.service.state.lock().unwrap();
            assert_eq!(
                state.entries.iter().flatten().next().unwrap().child.id(),
                pid
            );
        }
        assert!(!drain.try_seal_absence());
        original.stdin.take(); // Actual child exits naturally on EOF.
        reaper.await_free(1);
        original.assert_original_reaped();
        assert!(drain.try_seal_absence());
        assert!(drain.clone().try_seal_absence());
        assert!(reaper.reserve().is_err());
    }

    #[test]
    fn suspended_custody_is_reported_until_a_validated_rearm() {
        let reaper = TestService::new(1);
        let reservation = reaper.reserve().unwrap();
        let mut original = DrainChild::spawn();
        let pin = original.pin.try_clone().unwrap();
        reservation.preserve_suspended(original.child.take().unwrap(), Some(pin), "fixture");
        assert!(reaper.has_suspended_custody());
        assert_eq!(
            reaper.retry_preserved().unwrap(),
            RetryReport {
                rearmed: 1,
                retained: 0,
            }
        );
        assert!(!reaper.has_suspended_custody());
        original.stdin.take();
        reaper.await_free(1);
        original.assert_original_reaped();

        let reservation = reaper.reserve().unwrap();
        let mut missing = DrainChild::spawn();
        reservation.preserve_suspended(missing.child.take().unwrap(), None, "fixture");
        assert!(reaper.has_suspended_custody());
        assert_eq!(
            reaper.retry_preserved().unwrap(),
            RetryReport {
                rearmed: 0,
                retained: 1,
            }
        );
        assert!(reaper.has_suspended_custody());
        missing.stdin.take();
    }

    #[test]
    fn exit_drain_keeps_exited_suspended_original_until_explicit_exact_recovery() {
        let reaper = TestService::new(1);
        let reservation = reaper.reserve().unwrap();
        let mut original = DrainChild::spawn();
        let pin = original.pin.try_clone().unwrap();
        reaper.service.close_admission();
        let drain = ExitDrain {
            service: Some(reaper.service.clone()),
        };
        let observed = drain.progress_epoch();
        reservation.preserve_suspended(
            original.child.take().unwrap(),
            Some(pin),
            "fixture suspended original",
        );
        drain.wait_for_progress(observed);
        assert!(!drain.try_seal_absence());
        assert!(drain.pending_description().contains("1 suspended"));
        original.stdin.take();
        let mut poll = libc::pollfd {
            fd: original.pin.exit_readiness().as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        assert_eq!(unsafe { libc::poll(&mut poll, 1, 5000) }, 1);
        assert_ne!(poll.revents & libc::POLLIN, 0);
        assert!(
            !drain.try_seal_absence(),
            "observed death is not original-child reaping"
        );
        assert_eq!(reaper.free(), 0);
        let report = reaper.retry_preserved().unwrap();
        assert_eq!(
            report,
            RetryReport {
                rearmed: 1,
                retained: 0
            }
        );
        reaper.await_free(1);
        original.assert_original_reaped();
        assert!(drain.try_seal_absence());
        assert!(
            reaper.reserve().is_err(),
            "recovery cannot reopen spawn admission"
        );
    }

    #[test]
    fn exit_drain_progress_wait_cannot_lose_final_credit_release_or_custody_fault() {
        use std::sync::mpsc;
        let reaper = TestService::new(1);
        let reservation = reaper.reserve().unwrap();
        reaper.service.close_admission();
        let drain = ExitDrain {
            service: Some(reaper.service.clone()),
        };
        let observed = drain.progress_epoch();
        assert!(!drain.try_seal_absence());
        drop(reservation); // Release BEFORE entering wait: must not sleep forever.
        drain.wait_for_progress(observed);
        assert!(drain.try_seal_absence());

        let reaper = TestService::new(1);
        let reservation = reaper.reserve().unwrap();
        reaper.service.close_admission();
        let drain = ExitDrain {
            service: Some(reaper.service.clone()),
        };
        let observed = drain.progress_epoch();
        let (finished, finished_rx) = mpsc::channel();
        thread::scope(|scope| {
            let waiter = scope.spawn(|| {
                drain.wait_for_progress(observed);
                finished.send(()).unwrap();
            });
            reaper
                .service
                .fail("fixture fatal worker with caller-held original credit");
            let result = finished_rx.recv_timeout(Duration::from_secs(5));
            // Even if the tested fault notification regresses, release wakes
            // the waiter before asserting, so this control cannot strand it.
            drop(reservation);
            waiter.join().unwrap();
            result.expect("custody failure must wake the pending-exit observer");
        });
        assert!(
            drain.try_seal_absence(),
            "a failed worker with no remaining owner is absent"
        );
    }

    #[test]
    fn initialization_failure_can_retry_and_the_real_worker_reaps_its_original_child() {
        use std::sync::atomic::AtomicUsize;

        let initializer = ServiceInitializer::new();
        let attempts = AtomicUsize::new(0);
        let failure = initializer
            .get_or_start(|| {
                attempts.fetch_add(1, Ordering::SeqCst);
                Err(io::Error::from_raw_os_error(libc::EAGAIN))
            })
            .err()
            .expect("the failed admission must remain a failure");
        assert_eq!(failure.raw_os_error(), Some(libc::EAGAIN));
        assert!(initializer.get().is_none());

        let mut cleanup = None;
        let service = initializer
            .get_or_start(|| {
                attempts.fetch_add(1, Ordering::SeqCst);
                let reaper = TestService::new(1);
                let service = reaper.service.clone();
                cleanup = Some(reaper);
                Ok(service)
            })
            .unwrap();
        let reaper = cleanup.unwrap();
        let same = initializer
            .get_or_start(|| panic!("a successful service must not be restarted"))
            .unwrap();
        assert!(Arc::ptr_eq(&service, &same));
        assert_eq!(attempts.load(Ordering::SeqCst), 2);

        let reservation = same.reserve().unwrap();
        let mut child = Probe::spawn(&["-c", "exit 23"]);
        child.handoff(reservation);
        reaper.await_free(1);
        assert!(child.child.is_none());
        assert_reaped(&child.pin);
        assert!(!service.has_outstanding_ownership());
        assert!(!service.has_retained_ownership());
    }

    #[test]
    fn concurrent_initialization_installs_one_worker_and_shares_its_admission_budget() {
        use std::sync::{Barrier, atomic::AtomicUsize};

        const CALLERS: usize = 8;
        let initializer = ServiceInitializer::new();
        let attempts = AtomicUsize::new(0);
        let cleanup = Mutex::new(None);
        let start = Barrier::new(CALLERS + 1);
        let owners = thread::scope(|scope| {
            let mut callers = Vec::new();
            for _ in 0..CALLERS {
                callers.push(scope.spawn(|| {
                    start.wait();
                    let owner = initializer
                        .get_or_start(|| {
                            attempts.fetch_add(1, Ordering::SeqCst);
                            let reaper = TestService::new(CALLERS);
                            let service = reaper.service.clone();
                            *cleanup.lock().unwrap() = Some(reaper);
                            Ok(service)
                        })
                        .unwrap();
                    let reservation = owner.reserve().unwrap();
                    (owner, reservation)
                }));
            }
            start.wait();
            callers
                .into_iter()
                .map(|caller| caller.join().unwrap())
                .collect::<Vec<_>>()
        });
        let reaper = cleanup.into_inner().unwrap().unwrap();
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
        let installed = initializer.get().unwrap();
        assert!(
            owners
                .iter()
                .all(|(owner, _)| Arc::ptr_eq(owner, installed))
        );
        assert_eq!(reaper.free(), 0);
        assert_eq!(
            installed.reserve().unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        drop(owners);
        reaper.await_free(CALLERS);
        assert!(!installed.has_outstanding_ownership());
    }

    #[test]
    fn installed_service_failure_is_not_replaced_and_keeps_original_child_custody() {
        let initializer = ServiceInitializer::new();
        let mut cleanup = None;
        let service = initializer
            .get_or_start(|| {
                let reaper = TestService::new(1);
                let service = reaper.service.clone();
                cleanup = Some(reaper);
                Ok(service)
            })
            .unwrap();
        let reaper = cleanup.unwrap();
        let reservation = service.reserve().unwrap();
        let mut child = Probe::spawn(&["-c", "exec /bin/sleep 600"]);
        let original_pid = child.child.as_ref().unwrap().id();
        child.handoff(reservation);
        service.fail("fixture installed worker failed with retained custody");

        let same = initializer
            .get_or_start(|| panic!("installed failure must not start a replacement worker"))
            .unwrap();
        assert!(Arc::ptr_eq(&service, &same));
        assert!(same.has_retained_ownership());
        assert!(same.has_outstanding_ownership());
        assert!(
            same.reserve()
                .unwrap_err()
                .to_string()
                .contains("fixture installed")
        );
        assert!(same.retry_preserved().is_err());
        assert_eq!(reaper.free(), 0);
        assert_eq!(
            service.state.lock().unwrap().entries[0]
                .as_ref()
                .unwrap()
                .child
                .id(),
            original_pid,
            "failed installed service must retain the SAME original child"
        );
        assert!(child.child.is_none());
        // Existing Probe/TestService owners retain failure-only exact child
        // cleanup and actual worker join; production never signals here.
    }

    #[test]
    fn failed_worker_without_retained_custody_is_not_a_shutdown_ownership_error() {
        let reaper = TestService::new(1);
        let reservation = reaper.reserve().unwrap();
        reaper
            .service
            .fail("fixture failed worker without retained child");
        // An ordinary spawn credit alone is not retained child custody.
        assert_eq!(reaper.retained_custody_error(), None);
        drop(reservation);
        assert_eq!(reaper.retained_custody_error(), None);
    }

    #[test]
    fn failed_descriptor_preparation_keeps_the_original_child_in_its_cleanup_owner() {
        let reaper = TestService::new(1);
        let reservation = reaper.service.reserve().unwrap();
        let mut owned = Probe::spawn(&["-c", "exec /bin/sleep 600"]);
        let pid = owned.child.as_ref().unwrap().id();
        let error = owned
            .take_with_pin(Err(io::Error::from_raw_os_error(libc::EMFILE)))
            .unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::EMFILE));
        assert_eq!(owned.child.as_ref().unwrap().id(), pid);
        assert!(owned.child.as_mut().unwrap().try_wait().unwrap().is_none());
        assert_eq!(reaper.free(), 0);
        assert!(reaper.service.state.lock().unwrap().entries[0].is_none());

        // The original owner and its existing credit remain usable after the
        // preparation failure; the exact original wait must release the slot.
        owned.handoff(reservation);
        owned.signal(libc::SIGKILL);
        reaper.await_free(1);
        assert!(!reaper.service.has_outstanding_ownership());
    }

    #[test]
    fn exited_exact_child_is_reaped_without_consuming_an_unrelated_status() {
        let reaper = TestService::new(1);
        let reservation = reaper.service.reserve().unwrap();
        let mut unrelated = Probe::spawn(&["-c", "exit 19"]);
        let mut owned = Probe::spawn(&["-c", "exit 7"]);
        let pid = owned.child.as_ref().unwrap().id();
        owned.handoff(reservation);
        reaper.await_free(1);
        assert!(
            !std::path::Path::new(&format!("/proc/{pid}")).exists(),
            "the original child status must be consumed, not merely observed"
        );
        assert_eq!(
            unrelated.child.as_mut().unwrap().wait().unwrap().code(),
            Some(19),
            "the reaper must never wait on another owner's child"
        );
        assert!(reaper.service.reserve().is_ok());
    }

    #[test]
    fn capacity_is_reserved_before_spawn_and_stays_owned_until_retained_child_exit() {
        let reaper = TestService::new(1);
        assert!(!reaper.service.has_outstanding_ownership());
        let reservation = reaper.service.reserve().unwrap();
        assert!(
            reaper.service.has_outstanding_ownership(),
            "pre-registry spawn ownership must fence idle exit"
        );
        assert!(
            !reaper.service.has_retained_ownership(),
            "a caller-held credit is not an independent retained child"
        );
        assert_eq!(
            reaper.service.reserve().unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        let mut owned = Probe::spawn(&["-c", "exec /bin/sleep 600"]);
        owned.handoff(reservation);
        assert!(reaper.service.has_retained_ownership());
        assert_eq!(reaper.free(), 0);
        assert_eq!(
            reaper.service.reserve().unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        owned.signal(libc::SIGKILL);
        reaper.await_free(1);
        assert!(
            !reaper.service.has_outstanding_ownership(),
            "only exact reaping releases the idle ownership fence"
        );
        assert!(!reaper.service.has_retained_ownership());
        assert!(reaper.service.reserve().is_ok());
    }

    #[test]
    fn quarantined_original_child_stays_visible_through_rollback_handoff_and_slot_reuse() {
        let reaper = TestService::new(1);
        let reservation = reaper.service.reserve().unwrap();
        let ticket = reservation.ticket;
        let mut owned = Probe::spawn(&["-c", "exec /bin/sleep 600"]);
        assert!(!reaper.service.has_retained_ownership());
        reservation.quarantine();
        reservation.quarantine();
        assert!(
            reaper.service.has_retained_ownership(),
            "the final-cleanup queue must not hide this original child"
        );
        reaper.service.fail_wake.store(true, Ordering::Release);
        let (child, pin) = owned.take_with_pin(owned.pin.try_clone()).unwrap();
        let (error, child, pin, reservation) = reservation.retain(child, pin).unwrap_err();
        owned.child = Some(child);
        assert!(error.to_string().contains("injected"));
        assert!(
            reaper.service.has_retained_ownership(),
            "a rolled-back transfer still belongs to final cleanup"
        );
        assert_eq!(
            reaper.service.state.lock().unwrap().quarantined[0],
            Some(ticket)
        );
        drop(pin);
        reaper.service.fail_wake.store(false, Ordering::Release);
        owned.handoff(reservation);
        assert!(reaper.service.has_retained_ownership());
        owned.signal(libc::SIGKILL);
        reaper.await_free(1);
        assert!(!reaper.service.has_retained_ownership());
        let next = reaper.service.reserve().unwrap();
        assert_ne!(next.ticket, ticket);
        assert!(
            !reaper.service.has_retained_ownership(),
            "a recycled slot must not inherit the previous owner's quarantine"
        );
    }

    #[test]
    fn direct_original_child_wait_then_reservation_drop_releases_quarantined_ownership() {
        let reaper = TestService::new(1);
        let reservation = reaper.service.reserve().unwrap();
        let mut owned = Probe::spawn(&["-c", "exit 23"]);
        reservation.quarantine();
        assert!(reaper.service.has_retained_ownership());
        assert_eq!(
            owned.child.as_mut().unwrap().wait().unwrap().code(),
            Some(23)
        );
        assert!(
            reaper.service.has_retained_ownership(),
            "the caller must publish its completed ownership release"
        );
        drop(reservation);
        assert!(!reaper.service.has_retained_ownership());
        assert!(!reaper.service.has_outstanding_ownership());
        assert_eq!(reaper.free(), 1);
    }

    #[test]
    fn failed_spawn_and_unused_reservation_drop_return_their_credit() {
        let reaper = TestService::new(1);
        let reservation = reaper.service.reserve().unwrap();
        assert!(
            std::process::Command::new("/nonexistent/cagents-fixture-child")
                .spawn()
                .is_err()
        );
        drop(reservation);
        assert_eq!(reaper.free(), 1);
        assert!(!reaper.service.has_outstanding_ownership());
        drop(reaper.service.reserve().unwrap());
        assert_eq!(reaper.free(), 1);
    }

    #[test]
    fn wrong_pin_returns_original_child_descriptor_and_reservation_without_transfer() {
        let reaper = TestService::new(1);
        let reservation = reaper.service.reserve().unwrap();
        let mut owned = Probe::spawn(&["-c", "exec /bin/sleep 600"]);
        let mut unrelated = Probe::spawn(&["-c", "exec /bin/sleep 600"]);
        let (child, wrong) = owned.take_with_pin(unrelated.pin.try_clone()).unwrap();
        let pid = child.id();
        let fd = wrong.exit_readiness().as_raw_fd();
        let (error, child, returned, reservation) = reservation.retain(child, wrong).unwrap_err();
        owned.child = Some(child);
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(owned.child.as_ref().unwrap().id(), pid);
        assert_eq!(returned.exit_readiness().as_raw_fd(), fd);
        assert_eq!(reaper.free(), 0);
        assert!(
            unrelated
                .child
                .as_mut()
                .unwrap()
                .try_wait()
                .unwrap()
                .is_none()
        );
        drop(returned);
        drop(reservation);
        assert_eq!(reaper.free(), 1);
    }

    #[test]
    fn failed_wakeup_rolls_back_transfer_and_preserves_all_exact_ownership_objects() {
        let reaper = TestService::new(1);
        let reservation = reaper.service.reserve().unwrap();
        let ticket = reservation.ticket;
        let mut owned = Probe::spawn(&["-c", "exec /bin/sleep 600"]);
        let (child, pin) = owned.take_with_pin(owned.pin.try_clone()).unwrap();
        let pid = child.id();
        let fd = pin.exit_readiness().as_raw_fd();
        reaper.service.fail_wake.store(true, Ordering::Release);
        let (error, child, returned, reservation) = reservation.retain(child, pin).unwrap_err();
        owned.child = Some(child);
        assert!(error.to_string().contains("injected"));
        assert_eq!(owned.child.as_ref().unwrap().id(), pid);
        assert_eq!(returned.exit_readiness().as_raw_fd(), fd);
        assert_eq!(reservation.ticket, ticket);
        assert_eq!(reaper.free(), 0);
        assert!(
            reaper
                .service
                .state
                .lock()
                .unwrap()
                .entries
                .iter()
                .all(Option::is_none)
        );
        drop(returned);
        drop(reservation);
        assert_eq!(reaper.free(), 1);
    }

    #[test]
    fn final_drop_after_wake_failure_preserves_originals_without_returning_credit() {
        let reaper = TestService::new(1);
        let reservation = reaper.service.reserve().unwrap();
        let mut owned = Probe::spawn(&["-c", "exec /bin/sleep 600"]);
        let (child, pin) = owned.take_with_pin(owned.pin.try_clone()).unwrap();
        let pid = child.id();
        reaper.service.fail_wake.store(true, Ordering::Release);
        let (error, child, pin, reservation) = reservation.retain(child, pin).unwrap_err();
        reservation.preserve_suspended(child, Some(pin), &error.to_string());
        let state = reaper.service.state.lock().unwrap();
        let entry = state.entries[0].as_ref().unwrap();
        assert_eq!(entry.child.id(), pid);
        assert!(entry.suspended && entry.pin.is_some());
        assert!(state.free.is_empty());
        assert!(state.failure.as_ref().unwrap().contains("injected"));
        drop(state);
        assert!(
            reaper.service.reserve().is_err(),
            "suspended ownership must stop new admission"
        );
    }

    #[test]
    fn failed_pin_capture_preserves_original_child_without_inventing_reaping_authority() {
        let reaper = TestService::new(1);
        let reservation = reaper.service.reserve().unwrap();
        let mut owned = Probe::spawn(&["-c", "exec /bin/sleep 600"]);
        let child = owned.child.take().unwrap();
        let pid = child.id();
        reservation.preserve_suspended(child, None, "spawn-time pin capture failed");
        assert!(
            reaper.service.has_outstanding_ownership(),
            "missing registry/pin cannot make an owned child disappear from the idle census"
        );
        assert!(reaper.service.has_retained_ownership());
        let state = reaper.service.state.lock().unwrap();
        let entry = state.entries[0].as_ref().unwrap();
        assert_eq!(entry.child.id(), pid);
        assert!(entry.suspended && entry.pin.is_none());
        assert!(state.free.is_empty());
        drop(state);
        assert!(reaper.service.reserve().is_err());
        assert!(
            owned.pin.exited().is_ok_and(|exited| !exited),
            "the fixture retains its own independent cleanup authority"
        );
    }

    #[test]
    fn explicit_retry_rearms_only_retained_valid_pins_and_reaps_after_exit() {
        let reaper = TestService::new(1);
        let reservation = reaper.service.reserve().unwrap();
        let mut owned = Probe::spawn(&["-c", "exec /bin/sleep 600"]);
        let (child, pin) = owned.take_with_pin(owned.pin.try_clone()).unwrap();
        reservation.quarantine();
        reservation.preserve_suspended(child, Some(pin), "fixture transfer failure");
        reaper.service.fail_wake.store(true, Ordering::Release);
        assert!(reaper.service.retry_preserved().is_err());
        assert!(
            reaper.service.state.lock().unwrap().entries[0]
                .as_ref()
                .unwrap()
                .suspended
        );
        assert_eq!(reaper.free(), 0);
        reaper.service.fail_wake.store(false, Ordering::Release);
        assert_eq!(
            reaper.service.retry_preserved().unwrap(),
            RetryReport {
                rearmed: 1,
                retained: 0
            }
        );
        assert_eq!(
            reaper.service.reserve().unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        owned.signal(libc::SIGKILL);
        reaper.await_free(1);
        assert!(!reaper.service.has_retained_ownership());
        assert!(reaper.service.reserve().is_ok());
    }

    #[test]
    fn explicit_retry_keeps_missing_and_wrong_pins_suspended_without_new_admission() {
        let reaper = TestService::new(2);
        let mut unrelated = Probe::spawn(&["-c", "exec /bin/sleep 600"]);
        let mut missing = Probe::spawn(&["-c", "exec /bin/sleep 600"]);
        let mut wrong = Probe::spawn(&["-c", "exec /bin/sleep 600"]);
        let missing_reservation = reaper.service.reserve().unwrap();
        let reservation = reaper.service.reserve().unwrap();
        missing_reservation.preserve_suspended(missing.child.take().unwrap(), None, "missing fd");
        reaper.service.reserve().unwrap_err();
        let (child, pin) = wrong.take_with_pin(unrelated.pin.try_clone()).unwrap();
        reservation.preserve_suspended(child, Some(pin), "wrong fd");
        assert_eq!(
            reaper.service.retry_preserved().unwrap(),
            RetryReport {
                rearmed: 0,
                retained: 2
            }
        );
        assert!(reaper.service.reserve().is_err());
        assert!(
            reaper
                .service
                .state
                .lock()
                .unwrap()
                .entries
                .iter()
                .flatten()
                .all(|entry| entry.suspended)
        );
        assert!(
            unrelated
                .child
                .as_mut()
                .unwrap()
                .try_wait()
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn explicit_retry_refuses_a_stopped_worker_even_with_a_valid_retained_pin() {
        let mut reaper = TestService::new(1);
        let reservation = reaper.service.reserve().unwrap();
        let mut owned = Probe::spawn(&["-c", "exec /bin/sleep 600"]);
        let (child, pin) = owned.take_with_pin(owned.pin.try_clone()).unwrap();
        reservation.preserve_suspended(child, Some(pin), "fixture failure");
        reaper.service.state.lock().unwrap().stopping = true;
        reaper.service.wake().unwrap();
        reaper.worker.take().unwrap().join().unwrap();
        reaper.service.state.lock().unwrap().stopping = false;
        assert!(reaper.service.retry_preserved().is_err());
        assert_eq!(reaper.free(), 0);
        assert!(
            reaper.service.state.lock().unwrap().entries[0]
                .as_ref()
                .unwrap()
                .suspended
        );
    }

    #[test]
    fn many_retained_children_share_one_service_and_reuse_only_reaped_credits() {
        let reaper = TestService::new(8);
        let mut children = Vec::new();
        for _ in 0..8 {
            let reservation = reaper.service.reserve().unwrap();
            let mut child = Probe::spawn(&["-c", "exec /bin/sleep 600"]);
            child.handoff(reservation);
            children.push(child);
        }
        assert_eq!(reaper.free(), 0);
        for child in &children {
            child.signal(libc::SIGKILL);
        }
        reaper.await_free(8);
        assert!(
            reaper
                .service
                .state
                .lock()
                .unwrap()
                .entries
                .iter()
                .all(Option::is_none)
        );
    }
}
