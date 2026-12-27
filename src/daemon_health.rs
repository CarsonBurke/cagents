//! Process-local transport health. Only bounded daemon requests contribute;
//! an idle subscription socket has no reply outstanding and is not a probe.
//!
//! The window's primary daemon has the health its banner shows. Each other
//! device this process has connected, and that has reported its ID, has a
//! health of its own, read from the requests that reach its bridge, so a
//! window that shows several devices can tell which one went away or came
//! back.
use crate::{
    control::ControlError,
    device::DeviceKey,
    terminal::ipc::{DaemonStatus, FrameError, ShutdownState},
};
use std::{
    collections::HashMap,
    io,
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime},
};
use tokio::sync::watch;

mod disk;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum State {
    #[default]
    Responsive,
    Unresponsive {
        since: SystemTime,
        timeout: Duration,
        /// It seems to be waiting for storage; see `disk`.
        disk: bool,
    },
    /// It went away a moment ago, and as a rule another takes its place at
    /// once, as in an update. It is looked for all the while (see
    /// [`follow_absence`]), so nothing is said of it yet.
    Away {
        since: SystemTime,
    },
    Unreachable {
        since: SystemTime,
    },
    Incompatible {
        since: SystemTime,
        actual: u16,
    },
    /// It refuses requests while its chats and terminals close.
    Stopping {
        since: SystemTime,
        /// It said that it couldn't confirm they had closed. It tries again
        /// on its own, so this holds until it has ended.
        blocked: bool,
    },
}

impl State {
    pub fn unavailable(&self) -> bool {
        !matches!(self, Self::Responsive)
    }
}

/// A request that has begun, as of the replies recorded so far: a reply to
/// the same daemon recorded after it began fences its outcome.
#[derive(Clone, Copy)]
#[doc(hidden)]
pub struct Request(u64);
/// Counts every reply recorded by any monitor, so a request can begin
/// before it is known which daemon it reaches.
static REPLIES: AtomicU64 = AtomicU64::new(0);
struct Observation {
    state: State,
    /// [`REPLIES`] as of this daemon's latest recorded reply.
    replied: u64,
    /// Whether a thread reads how its stop is going; see [`follow_stop`].
    stop_followed: bool,
    /// Whether a thread looks for why it is silent; see [`follow_silence`].
    silence_followed: bool,
    /// The last time that it went away; see [`follow_absence`].
    absence: Option<Absence>,
    /// Whether a thread looks for it.
    absence_followed: bool,
    /// When the last absence ended, and how much longer nothing would have been
    /// said of it.
    spared: Option<(Instant, Duration)>,
    /// How often it has become available again after it was not.
    returns: u64,
}
#[derive(Clone, Copy)]
struct Absence {
    began: Instant,
    /// Until when nothing is said of it.
    quiet_until: Instant,
    /// Until when it is looked for.
    until: Instant,
}
struct Monitor {
    state: Mutex<Observation>,
    /// Notified with every change, as when [`Observation::returns`] grows.
    changed: Condvar,
    sender: watch::Sender<State>,
}
impl Monitor {
    fn new() -> Self {
        let (sender, _) = watch::channel(State::Responsive);
        Self {
            state: Mutex::new(Observation::new()),
            changed: Condvar::new(),
            sender,
        }
    }
    #[cfg(test)]
    fn begin(&self) -> Request {
        begin()
    }
    #[cfg(test)]
    fn observe(&self, outcome: Outcome, now: SystemTime) {
        self.observe_request(outcome, now, self.begin());
    }
    /// Has the time in which a daemon that went away is looked for pass.
    #[cfg(test)]
    fn over(&self) {
        let mut observation = self.state.lock().unwrap();
        let absence = observation.absence.as_mut().unwrap();
        absence.quiet_until = absence.began;
        absence.until = absence.began;
    }
    fn observe_request(&self, outcome: Outcome, now: SystemTime, request: Request) {
        let mut observation = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(next) = observation.observe(outcome, now, request) {
            tracing::warn!(?next, "daemon transport health changed");
            self.sender.send_replace(next);
            self.changed.notify_all();
        }
    }
    fn observe_stop_status(&self, shutdown: ShutdownState, now: SystemTime, request: Request) {
        let mut observation = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let (outcome, request) = if matches!(observation.state, State::Stopping { .. }) {
            // While the stop continues, apply the status against this
            // monitor's latest reply so `inspect_daemon`'s own transport
            // replies on a local primary do not fence `Running` or
            // `CleanupFailed`.
            (Outcome::Shutdown(shutdown), Request(observation.replied))
        } else {
            match shutdown {
                // Once health has already left `Stopping`, a stale stopping
                // status must not revert it back to `Stopping`.
                ShutdownState::Draining | ShutdownState::CleanupFailed { .. } => return,
                // A serving daemon can still recover from `Unreachable` or
                // `Unresponsive` while staying fenced against a newer
                // `Incompatible` mismatch recorded after `request`.
                ShutdownState::Running => (Outcome::Responsive, request),
            }
        };
        if let Some(next) = observation.observe(outcome, now, request) {
            tracing::warn!(?next, "daemon transport health changed");
            self.sender.send_replace(next);
            self.changed.notify_all();
        }
    }
    /// See [`wait_to_retry`].
    fn wait_to_retry(&self, given_up: impl Fn() -> bool) {
        // The delay and the returns so far are read together, so a return
        // between the failure and this wait is not slept through.
        let (returns, delay) = {
            let observation = self.state.lock().unwrap_or_else(|p| p.into_inner());
            (observation.returns, delay_while(&observation.state))
        };
        let deadline = Instant::now() + delay;
        while !given_up() {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return;
            }
            let observation = self.state.lock().unwrap_or_else(|p| p.into_inner());
            let (observation, _) = self
                .changed
                .wait_timeout_while(observation, left.min(GIVE_UP_POLL), |observation| {
                    observation.returns == returns
                })
                .unwrap_or_else(|p| p.into_inner());
            if observation.returns != returns {
                drop(observation);
                // Two waiters whose requests keep failing would otherwise
                // wake each other without a pause.
                std::thread::sleep(left.min(GIVE_UP_POLL));
                return;
            }
        }
    }
    /// Whether a stop has begun that nothing follows yet. The caller then
    /// follows it until [`Self::stop_continues`] says no.
    fn claim_stop(&self) -> bool {
        let mut observation = self.state.lock().unwrap_or_else(|p| p.into_inner());
        matches!(observation.state, State::Stopping { .. })
            && !std::mem::replace(&mut observation.stop_followed, true)
    }
    /// Whether a silence has begun that nothing looks into yet. The caller
    /// then does until [`Self::silence_lasts`] says no.
    fn claim_silence(&self) -> bool {
        let mut observation = self.state.lock().unwrap_or_else(|p| p.into_inner());
        matches!(observation.state, State::Unresponsive { .. })
            && !std::mem::replace(&mut observation.silence_followed, true)
    }
    /// When the silence that goes on began.
    fn silence_lasts(&self) -> Option<SystemTime> {
        let mut observation = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let began = match observation.state {
            State::Unresponsive { since, .. } => Some(since),
            _ => None,
        };
        observation.silence_followed = began.is_some();
        began
    }
    /// Says whether the silence since `began` seems to be the disk's, unless it
    /// ended.
    fn waits_for_disk(&self, began: SystemTime, waits: bool) {
        let mut observation = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if let State::Unresponsive { since, disk, .. } = &mut observation.state
            && *since == began
            && *disk != waits
        {
            *disk = waits;
            let state = observation.state.clone();
            tracing::warn!(
                waits,
                "whether the silent daemon waits for the disk changed"
            );
            self.sender.send_replace(state);
        }
    }
    /// Whether it has just gone away and nothing looks for it yet. The caller
    /// then does until [`Self::absence_lasts`] says no.
    fn claim_absence(&self) -> bool {
        let mut observation = self.state.lock().unwrap_or_else(|p| p.into_inner());
        observation.sought().is_some()
            && !std::mem::replace(&mut observation.absence_followed, true)
    }
    /// The absence that goes on, while it is worth looking for the daemon.
    fn absence_lasts(&self) -> Option<Absence> {
        let mut observation = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let sought = observation.sought();
        observation.absence_followed = sought.is_some();
        sought
    }
    /// Says that the daemon that went away is out of reach, unless one answers.
    fn mention_absence(&self) {
        let mut observation = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if let State::Away { since } = observation.state {
            let state = State::Unreachable { since };
            tracing::warn!(?state, "no daemon took the place of the last");
            observation.state = state.clone();
            self.sender.send_replace(state);
            self.changed.notify_all();
        }
    }
    /// See [`outwait_absence`].
    fn outwait_absence(&self) -> bool {
        let mut observation = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let Some(until) = observation
            .absence
            .filter(|_| matches!(observation.state, State::Away { .. }))
            .map(|absence| absence.quiet_until)
        else {
            return false;
        };
        // Whoever looks for it says how that ended. Past its time nobody does.
        while matches!(observation.state, State::Away { .. }) {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            (observation, _) = self
                .changed
                .wait_timeout(observation, left)
                .unwrap_or_else(|p| p.into_inner());
        }
        !matches!(observation.state, State::Unreachable { .. })
    }
    fn stop_continues(&self) -> bool {
        let mut observation = self.state.lock().unwrap_or_else(|p| p.into_inner());
        observation.stop_followed = matches!(observation.state, State::Stopping { .. });
        observation.stop_followed
    }
}
impl Observation {
    fn new() -> Self {
        Self {
            state: State::Responsive,
            replied: 0,
            stop_followed: false,
            silence_followed: false,
            absence: None,
            absence_followed: false,
            spared: None,
            returns: 0,
        }
    }
    /// The absence that goes on, while it is worth looking for the daemon. One
    /// that nothing was said of yet always is, as whoever looks says it.
    fn sought(&self) -> Option<Absence> {
        self.absence.filter(|absence| match self.state {
            State::Away { .. } => true,
            State::Unreachable { .. } => Instant::now() < absence.until,
            _ => false,
        })
    }
    /// How long nothing is said if it goes away now. What the window already
    /// says something of has no such time. One that keeps going away has it
    /// once, or nobody would hear of it.
    fn quiet(&self) -> Duration {
        match (&self.state, self.spared) {
            (State::Responsive, Some((ended, left))) if ended.elapsed() < SETTLED => left,
            (State::Responsive, _) => UNMENTIONED,
            _ => Duration::ZERO,
        }
    }
    /// Records `outcome`, and returns the new state if it changed.
    fn observe(&mut self, outcome: Outcome, now: SystemTime, request: Request) -> Option<State> {
        let quiet = self.quiet();
        let observation = self;
        // A compatible response already in flight before a newly observed
        // mismatch can belong to the previous daemon. It cannot clear that
        // mismatch. Preserve ordinary transport recovery's existing behavior.
        let compatible = matches!(outcome, Outcome::Responsive);
        let replied = !matches!(
            outcome,
            Outcome::TimedOut(_) | Outcome::WentAway | Outcome::Unreachable
        );
        if observation.replied > request.0
            && (!compatible || matches!(observation.state, State::Incompatible { .. }))
        {
            return None;
        }
        if replied {
            observation.replied = REPLIES.fetch_add(1, Ordering::Relaxed) + 1;
        }
        let state = &mut observation.state;
        let stopping = |blocked| match &*state {
            State::Stopping {
                since,
                blocked: before,
            } => State::Stopping {
                since: *since,
                blocked: blocked || *before,
            },
            _ => State::Stopping {
                since: now,
                blocked,
            },
        };
        let next = match outcome {
            // A stopping daemon still answers a few requests. Its end, or
            // what its successor says of itself, ends the stop.
            Outcome::Responsive if matches!(state, State::Stopping { .. }) => (*state).clone(),
            Outcome::Responsive | Outcome::Shutdown(ShutdownState::Running) => State::Responsive,
            Outcome::Shutdown(ShutdownState::Draining) => stopping(false),
            Outcome::Shutdown(ShutdownState::CleanupFailed { .. }) => stopping(true),
            // Its supervisor may take connections meanwhile, which nobody
            // answers.
            Outcome::TimedOut(_)
                if matches!(state, State::Incompatible { .. } | State::Away { .. }) =>
            {
                (*state).clone()
            }
            Outcome::TimedOut(timeout) => match &*state {
                State::Unresponsive { .. } => (*state).clone(),
                _ => State::Unresponsive {
                    since: now,
                    timeout,
                    disk: false,
                },
            },
            Outcome::Incompatible(actual) => State::Incompatible {
                since: match &*state {
                    State::Incompatible {
                        since,
                        actual: previous,
                    } if *previous == actual => *since,
                    _ => now,
                },
                actual,
            },
            // A dropped incompatible connection is not recovery. Only a
            // validated compatible response clears the actionable mismatch.
            Outcome::WentAway | Outcome::Unreachable
                if matches!(state, State::Incompatible { .. }) =>
            {
                (*state).clone()
            }
            // Another failure says no more than the first, and one that never
            // answered has not gone away.
            Outcome::WentAway
                if matches!(state, State::Away { .. } | State::Unreachable { .. }) =>
            {
                (*state).clone()
            }
            Outcome::WentAway if observation.replied != 0 => {
                let began = Instant::now();
                observation.absence = Some(Absence {
                    began,
                    quiet_until: began + quiet,
                    until: began + UNMENTIONED,
                });
                if quiet.is_zero() {
                    State::Unreachable { since: now }
                } else {
                    State::Away { since: now }
                }
            }
            Outcome::WentAway | Outcome::Unreachable => State::Unreachable {
                since: match &*state {
                    State::Away { since } | State::Unreachable { since } => *since,
                    _ => now,
                },
            },
        };
        if *state == next {
            return None;
        }
        if state.unavailable() && !next.unavailable() {
            observation.returns += 1;
            if let Some(absence) = observation.absence.take() {
                let ended = Instant::now();
                let left = absence.quiet_until.saturating_duration_since(ended);
                observation.spared = Some((ended, left));
            }
        }
        *state = next.clone();
        Some(next)
    }
}
#[derive(Clone, Copy)]
enum Outcome {
    Responsive,
    TimedOut(Duration),
    /// Its connection ended or was refused, and it is looked for.
    WentAway,
    Unreachable,
    Incompatible(u16),
    /// What the daemon said of its own stop, as it refused a request or was
    /// asked for its status.
    Shutdown(ShutdownState),
}
fn monitor() -> &'static Monitor {
    static MONITOR: OnceLock<Monitor> = OnceLock::new();
    MONITOR.get_or_init(Monitor::new)
}
#[doc(hidden)]
pub fn begin() -> Request {
    Request(REPLIES.load(Ordering::Relaxed))
}

/// The health of each device other than the primary that a request has
/// reached, by its key.
struct Devices {
    observations: Mutex<HashMap<DeviceKey, Observation>>,
    sender: watch::Sender<Arc<HashMap<DeviceKey, State>>>,
}
impl Devices {
    fn observe_request(
        &self,
        device: DeviceKey,
        outcome: Outcome,
        now: SystemTime,
        request: Request,
    ) {
        let mut observations = self.observations.lock().unwrap_or_else(|p| p.into_inner());
        let observation = observations.entry(device).or_insert(Observation::new());
        // A device's first answer is news too: until then, nothing said it
        // could be reached.
        let first = observation.replied == 0;
        let changed = observation.observe(outcome, now, request);
        if changed.is_some() || (first && observation.replied != 0) {
            tracing::info!(?device, state = ?observation.state, "device transport health changed");
            let states = observations
                .iter()
                .filter(|(_, observation)| {
                    observation.replied != 0 || observation.state.unavailable()
                })
                .map(|(device, observation)| (*device, observation.state.clone()))
                .collect();
            self.sender.send_replace(Arc::new(states));
        }
    }
}
fn devices() -> &'static Devices {
    static DEVICES: OnceLock<Devices> = OnceLock::new();
    DEVICES.get_or_init(|| Devices {
        observations: Mutex::default(),
        sender: watch::channel(Arc::default()).0,
    })
}
/// Subscribes to the health of each device other than the primary that has been
/// asked anything, those that have answered and those that never could.
pub fn subscribe_devices() -> watch::Receiver<Arc<HashMap<DeviceKey, State>>> {
    devices().sender.subscribe()
}
/// Whose daemon a socket reaches: the primary's, or another device's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[doc(hidden)]
pub enum Target {
    Primary,
    Device(DeviceKey),
}
fn observe(target: Target, outcome: Outcome, request: Request) {
    let now = SystemTime::now();
    match target {
        Target::Primary => {
            let outcome = match outcome {
                Outcome::Unreachable if follows_absences() => Outcome::WentAway,
                Outcome::TimedOut(_) if follows_absences() && supervisor_stands_in() => {
                    Outcome::WentAway
                }
                outcome => outcome,
            };
            monitor().observe_request(outcome, now, request);
            follow_absence();
            follow_stop();
            follow_silence();
        }
        Target::Device(device) => {
            // Nothing follows another device's stop, so it reads as before:
            // reachable until it isn't.
            let outcome = match outcome {
                Outcome::Shutdown(_) => Outcome::Responsive,
                outcome => outcome,
            };
            devices().observe_request(device, outcome, now, request);
        }
    }
}
/// Whether this process looks for the primary daemon once it goes away, as a
/// window on this computer does. A device's bridge has its own way back.
fn follows_absences() -> bool {
    monitor().sender.receiver_count() > 0 && !crate::device::is_remote()
}
/// Whether the primary daemon is gone though its socket takes connections.
fn supervisor_stands_in() -> bool {
    crate::terminal::ipc::daemon_socket_path()
        .is_ok_and(|socket| crate::control::daemon_returns(&socket))
}
/// How long a window says nothing of a daemon that went away, and looks for
/// the next without a pause.
pub const UNMENTIONED: Duration = Duration::from_secs(10);
/// How long it says nothing while nobody is bringing the next, as after
/// `cagents daemon stop`. An update or a restart has begun to by then.
const UNPROMISED: Duration = Duration::from_secs(2);
/// How long one that came back must stay for its next absence to be a new one.
const SETTLED: Duration = Duration::from_secs(60);
/// The pause between two looks for a daemon that went away. A look costs one
/// refused connection, and one thread looks for the whole window.
const ABSENCE_POLL: Duration = Duration::from_millis(40);
/// Looks for the daemon that takes the place of the one that went away, and
/// says that there is none after [`UNMENTIONED`], or once nobody is bringing
/// one. It starts none.
fn follow_absence() {
    if !monitor().claim_absence() {
        return;
    }
    let follow = || {
        while let Some(absence) = monitor().absence_lasts() {
            let quiet = Instant::now() < absence.quiet_until;
            if !quiet {
                monitor().mention_absence();
            }
            // Its answer is recorded by the attempt.
            if let Ok(socket) = crate::terminal::ipc::daemon_socket_path() {
                let until = if quiet {
                    absence.quiet_until
                } else {
                    absence.until
                };
                let _ = crate::control::ControlClient::connect_with_hangup_before(
                    &socket,
                    until,
                    |_| Ok(()),
                );
                if absence.began.elapsed() >= UNPROMISED
                    && !crate::control::daemon_is_coming(&socket)
                {
                    monitor().mention_absence();
                }
            }
            if monitor().absence_lasts().is_some() {
                std::thread::sleep(ABSENCE_POLL);
            }
        }
    };
    if let Err(error) = std::thread::Builder::new()
        .name("daemon-absence".into())
        .spawn(follow)
    {
        // Nobody would say how it ended, so it is out of reach now.
        tracing::warn!(%error, "could not look for the daemon that went away");
        monitor().mention_absence();
        let mut observation = monitor().state.lock().unwrap_or_else(|p| p.into_inner());
        observation.absence_followed = false;
    }
}
/// Waits while the daemon at `path` is [`State::Away`]. Whether it was, and
/// another answers now, so that asking again is worth it. The thread that
/// draws the window never waits.
pub(crate) fn outwait_absence(path: &Path) -> bool {
    std::thread::current().name() != Some("main")
        && selected_socket(path)
        && monitor().outwait_absence()
}
/// How often a stopping daemon is asked how its stop is going.
const STOP_POLL: Duration = Duration::from_secs(2);
/// How many transport failures in a row must happen before a stopping daemon
/// is treated as unreachable or unresponsive. A single transient blip on a
/// remote connection during a drain should not end the follow.
const STOP_FAILURES: u32 = 2;
/// The socket used to read a stopping primary daemon's status without
/// starting a replacement daemon.
fn stop_status_socket_path() -> io::Result<PathBuf> {
    crate::terminal::existing_daemon_socket_path()
}
/// Reads the status of a primary daemon that is stopping until that stop has
/// ended: only the status says that it is stuck, or that the daemon answering
/// now is another one. The reads neither start a daemon nor stop one.
fn follow_stop() {
    if !monitor().claim_stop() {
        return;
    }
    let follow = || {
        follow_stop_with(
            monitor(),
            stop_status_socket_path,
            crate::control::ControlClient::inspect_daemon,
            || std::thread::sleep(STOP_POLL),
        );
        follow_silence();
    };
    if let Err(error) = std::thread::Builder::new()
        .name("daemon-stop-status".into())
        .spawn(follow)
    {
        // The next refusal tries again.
        tracing::warn!(%error, "could not follow the daemon's stop");
        let mut observation = monitor().state.lock().unwrap_or_else(|p| p.into_inner());
        observation.stop_followed = false;
    }
}
fn follow_stop_with(
    monitor: &Monitor,
    mut socket_path: impl FnMut() -> io::Result<PathBuf>,
    mut inspect: impl FnMut(&Path) -> Result<DaemonStatus, ControlError>,
    mut pause: impl FnMut(),
) {
    let mut failures = 0u32;
    while monitor.stop_continues() {
        if let Ok(socket) = socket_path() {
            let request = begin();
            let result = inspect(&socket);
            match &result {
                Ok(status) => {
                    failures = 0;
                    // One too old to say has answered as a serving daemon does.
                    let shutdown = status.shutdown.unwrap_or(ShutdownState::Running);
                    monitor.observe_stop_status(shutdown, SystemTime::now(), request);
                }
                Err(_) => {
                    // A remote primary's no-start bridge is ignored by
                    // `socket_target`, so its failure is recorded here.
                    if let Some(outcome) = control_outcome(&result) {
                        if matches!(outcome, Outcome::Unreachable | Outcome::TimedOut(_)) {
                            failures += 1;
                            if failures >= STOP_FAILURES {
                                monitor.observe_request(outcome, SystemTime::now(), request);
                            }
                        } else {
                            failures = 0;
                            monitor.observe_request(outcome, SystemTime::now(), request);
                        }
                    }
                }
            }
        }
        if !monitor.stop_continues() {
            break;
        }
        pause();
    }
}
/// How long after one look at why the daemon is silent comes the next.
const SILENCE_POLL: Duration = Duration::from_secs(2);
/// How many looks in a row must find no wait before the disk no longer seems
/// to be why. A struggling disk ends one wait only for the next to begin.
const CLEAR_LOOKS: u32 = 3;
/// Looks for why the primary daemon doesn't answer until it does. The daemon
/// is asked nothing. Finding its process stats the files it has open, so one on
/// a network drive that is gone can hold this thread, and no other, up.
fn follow_silence() {
    if !cfg!(target_os = "linux") || crate::device::is_remote() || !monitor().claim_silence() {
        return;
    }
    let follow = || {
        let mut clear = 0;
        while let Some(since) = monitor().silence_lasts() {
            if disk::holds_up_daemon() {
                clear = 0;
                monitor().waits_for_disk(since, true);
            } else {
                clear += 1;
                if clear >= CLEAR_LOOKS {
                    monitor().waits_for_disk(since, false);
                }
            }
            std::thread::sleep(SILENCE_POLL);
        }
    };
    if let Err(error) = std::thread::Builder::new()
        .name("daemon-silence".into())
        .spawn(follow)
    {
        // The next timeout tries again.
        tracing::warn!(%error, "could not look into why the daemon is silent");
        let mut observation = monitor().state.lock().unwrap_or_else(|p| p.into_inner());
        observation.silence_followed = false;
    }
}
pub fn current() -> State {
    monitor().sender.borrow().clone()
}
pub fn subscribe() -> watch::Receiver<State> {
    monitor().sender.subscribe()
}
fn selected_socket(path: &Path) -> bool {
    crate::terminal::ipc::daemon_socket_path().is_ok_and(|selected| selected == path)
}
/// Whose daemon `path` reaches, if this process watches its health: the
/// primary's, as before, or another connected device's that has reported
/// its ID.
fn socket_target(path: &Path) -> Option<Target> {
    if selected_socket(path) {
        return Some(Target::Primary);
    }
    socket_target_beside(crate::device::registry(), path, || {
        crate::terminal::ipc::local_daemon_socket_path().ok()
    })
}
/// Whose daemon `path`, which is not the primary's selected socket,
/// reaches in `registry`, with this computer's daemon socket given by
/// `local`.
#[doc(hidden)]
pub fn socket_target_beside(
    registry: &crate::device::DeviceRegistry,
    path: &Path,
    local: impl FnOnce() -> Option<PathBuf>,
) -> Option<Target> {
    let endpoint = registry.endpoint_of_socket_beside(path, local)?;
    match registry.key_of(endpoint)? {
        // The primary's other socket, such as its no-start bridge, has
        // never counted toward its banner.
        DeviceKey::Primary => None,
        device => Some(Target::Device(device)),
    }
}
fn stream_target(stream: &UnixStream) -> Option<Target> {
    stream
        .peer_addr()
        .ok()
        .and_then(|a| a.as_pathname().map(Path::to_owned))
        .and_then(|path| socket_target(&path))
}
fn timeout(error: &FrameError) -> bool {
    matches!(error, FrameError::Io(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut))
}
fn control_outcome<T>(result: &Result<T, ControlError>) -> Option<Outcome> {
    match result {
        Ok(_) => Some(Outcome::Responsive),
        Err(error) => failed_outcome(error),
    }
}
fn failed_outcome(error: &ControlError) -> Option<Outcome> {
    match error {
        ControlError::NotSent(error) => failed_outcome(error),
        ControlError::Remote { code, message, .. }
            if crate::control::is_daemon_stopping(*code, message) =>
        {
            Some(Outcome::Shutdown(ShutdownState::Draining))
        }
        ControlError::Remote { .. } => Some(Outcome::Responsive),
        ControlError::UnsupportedVersion { actual } => Some(Outcome::Incompatible(*actual)),
        ControlError::ReplyTimeout { timeout, .. } => Some(Outcome::TimedOut(*timeout)),
        ControlError::Connect(error)
            if matches!(
                error.kind(),
                io::ErrorKind::ConnectionRefused | io::ErrorKind::NotFound
            ) =>
        {
            Some(Outcome::Unreachable)
        }
        ControlError::ConnectionClosed => Some(Outcome::Unreachable),
        ControlError::Frame(FrameError::Io(error))
            if matches!(
                error.kind(),
                io::ErrorKind::ConnectionReset
                    | io::ErrorKind::BrokenPipe
                    | io::ErrorKind::UnexpectedEof
            ) =>
        {
            Some(Outcome::Unreachable)
        }
        _ => None,
    }
}
pub(crate) fn connection<T>(path: &Path, result: &Result<T, ControlError>, request: Request) {
    if let Some(outcome) = control_outcome(result)
        && let Some(target) = socket_target(path)
    {
        observe(target, outcome, request);
    }
}
/// Report only an explicitly decoded version; malformed frames do not prove
/// what protocol the peer speaks. Socket selection fences remote/other hosts.
#[doc(hidden)]
pub fn incompatible(path: &Path, actual: u16, request: Request) {
    if let Some(target) = socket_target(path) {
        observe(target, Outcome::Incompatible(actual), request);
    }
}
pub(crate) fn incompatible_stream(stream: &UnixStream, actual: u16, request: Request) {
    if let Some(target) = stream_target(stream) {
        observe(target, Outcome::Incompatible(actual), request);
    }
}
pub(crate) fn connection_io(path: &Path, result: &io::Result<UnixStream>, request: Request) {
    if let Err(error) = result
        && matches!(
            error.kind(),
            io::ErrorKind::ConnectionRefused | io::ErrorKind::NotFound
        )
        && let Some(target) = socket_target(path)
    {
        observe(target, Outcome::Unreachable, request);
    }
}
pub(crate) fn request<T>(stream: &UnixStream, result: &Result<T, ControlError>, request: Request) {
    if let Some(outcome) = control_outcome(result)
        && let Some(target) = stream_target(stream)
    {
        observe(target, outcome, request);
    }
}
#[doc(hidden)]
pub fn frame(stream: &UnixStream, error: Option<&FrameError>, request: Request) {
    frame_with_budget(stream, error, request, None)
}

pub(crate) fn frame_with_budget(
    stream: &UnixStream,
    error: Option<&FrameError>,
    request: Request,
    budget: Option<Duration>,
) {
    if let Some(target) = stream_target(stream) {
        let outcome = match error {
            None => Some(Outcome::Responsive),
            Some(FrameError::Io(error))
                if matches!(
                    error.kind(),
                    io::ErrorKind::ConnectionReset
                        | io::ErrorKind::BrokenPipe
                        | io::ErrorKind::UnexpectedEof
                ) =>
            {
                Some(Outcome::Unreachable)
            }
            Some(error) if timeout(error) => Some(Outcome::TimedOut(
                budget
                    .or_else(|| stream.read_timeout().ok().flatten())
                    .unwrap_or(Duration::from_secs(5)),
            )),
            _ => None,
        };
        if let Some(outcome) = outcome {
            observe(target, outcome, request);
        }
    }
}
pub(crate) fn disconnected(stream: &UnixStream, request: Request) {
    if let Some(target) = stream_target(stream) {
        observe(target, Outcome::Unreachable, request);
    }
}
/// How long to leave the daemon alone before asking it again.
pub fn retry_delay() -> Duration {
    delay_while(&current())
}
/// How often a thread that waits to ask again looks whether it still should.
const GIVE_UP_POLL: Duration = Duration::from_millis(250);
/// Waits [`retry_delay`] on a thread that lost the daemon, or until
/// `given_up`. The wait ends early when a daemon that was away answers someone
/// else. One that was there all along ends nothing early, or a request that
/// keeps failing would be sent without a pause.
pub fn wait_to_retry(given_up: impl Fn() -> bool) {
    monitor().wait_to_retry(given_up);
}
fn delay_while(state: &State) -> Duration {
    // One that is stopping refuses at once, and its successor may be a moment
    // away, as it is when one has just gone.
    if state.unavailable() && !matches!(state, State::Stopping { .. } | State::Away { .. }) {
        Duration::from_secs(30)
    } else {
        Duration::from_secs(2)
    }
}
/// Whether a stringified daemon error describes a failed connection or reply.
pub fn is_transport_failure(message: &str) -> bool {
    let ipc_failure = message
        .split_once("I/O error while transferring IPC frame: ")
        .is_some_and(|(_, error)| {
            let error = error.to_ascii_lowercase();
            [
                "resource temporarily unavailable",
                "connection reset",
                "broken pipe",
                "failed to fill whole buffer",
                "unexpected end of file",
            ]
            .iter()
            .any(|transport| error.starts_with(transport))
        });
    ipc_failure
        || message.contains("Timed out waiting for the daemon response")
        || crate::control::says_unanswered(message)
        || message.contains("could not connect to the daemon: Connection refused")
        || message.contains("could not connect to the daemon: No such file or directory")
        || message.contains("the daemon closed the connection before responding")
        || message.contains("Daemon disconnected")
}

/// Suppress only transport diagnostics replaced by the persistent banner.
/// A provider or filesystem error remains a feature-level notice; a confirmed
/// protocol mismatch has its own persistent explanation and recovery action.
pub fn replaces_notice(state: &State, message: &str) -> bool {
    let protocol_failure = matches!(state, State::Incompatible { .. })
        && (message.contains("daemon protocol version")
            || message.contains("Daemon version mismatch"));
    let stopping = matches!(state, State::Stopping { .. })
        && message.contains(crate::terminal_ipc::DAEMON_STOPPING);
    protocol_failure || stopping || state.unavailable() && is_transport_failure(message)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn persistent_health_replaces_transport_notices_without_hiding_file_failures() {
        let offline = State::Unreachable {
            since: SystemTime::UNIX_EPOCH,
        };
        for error in [
            "Connection reset by peer (os error 104)",
            "Broken pipe (os error 32)",
            "failed to fill whole buffer",
        ] {
            let notice = format!(
                "Notification service unavailable: I/O error while transferring IPC frame: {error}"
            );
            assert!(replaces_notice(&offline, &notice));
            assert!(!replaces_notice(&State::Responsive, &notice));
            assert!(!replaces_notice(
                &offline,
                &format!("File save failed: {error}")
            ));
        }
        assert!(replaces_notice(
            &offline,
            "Couldn't view agents.\ncould not connect to the daemon: No such file or directory (os error 2)"
        ));
        // As this version says it, and as an older daemon does.
        for unanswered in [
            crate::control::unanswered(Duration::from_secs(5)),
            "the daemon did not answer within 5 s".into(),
        ] {
            assert!(replaces_notice(&offline, &unanswered), "{unanswered}");
        }
        assert!(!replaces_notice(
            &offline,
            "I/O error while transferring IPC frame: Permission denied (os error 13)"
        ));
        assert!(!replaces_notice(
            &offline,
            "the daemon protocol version is unsupported"
        ));
    }
    /// A daemon that is replaced is gone for a moment. Only one that nothing
    /// took the place of is out of reach, since it went.
    #[test]
    fn a_daemon_that_goes_away_is_out_of_reach_once_none_took_its_place() {
        let monitor = Monitor::new();
        let went = SystemTime::UNIX_EPOCH + Duration::from_secs(10);
        let later = went + Duration::from_secs(10);
        let is = |state: State| assert_eq!(*monitor.sender.borrow(), state);

        // Nothing says that one that never answered is about to.
        monitor.observe(Outcome::WentAway, went);
        is(State::Unreachable { since: went });
        assert!(!monitor.claim_absence());

        monitor.observe(Outcome::Responsive, went);
        monitor.observe(Outcome::WentAway, went);
        is(State::Away { since: went });
        assert!(monitor.claim_absence(), "it is looked for");
        assert!(!monitor.claim_absence(), "by one");
        monitor.observe(Outcome::WentAway, later);
        is(State::Away { since: went });
        // A connection that waits for the next daemon says nothing new.
        monitor.observe(Outcome::TimedOut(Duration::from_secs(5)), later);
        is(State::Away { since: went });
        assert!(monitor.absence_lasts().is_some());
        monitor.observe(Outcome::Responsive, later);
        is(State::Responsive);
        assert!(monitor.absence_lasts().is_none());
        monitor.mention_absence();
        is(State::Responsive);

        monitor.observe(Outcome::WentAway, went);
        assert!(monitor.claim_absence(), "each time it goes");
        monitor.mention_absence();
        is(State::Unreachable { since: went });
        // The reader knows, and the next daemon is still looked for.
        assert!(monitor.absence_lasts().is_some());
        monitor.observe(Outcome::WentAway, later);
        is(State::Unreachable { since: went });
        monitor.over();
        assert!(monitor.absence_lasts().is_none());
        assert!(!monitor.claim_absence());
    }

    /// What the window already says something of, as a stop or a silence, isn't
    /// followed by a silence of its own. Whoever comes next is looked for as
    /// well.
    #[test]
    fn a_daemon_that_was_stopping_is_said_to_be_gone_at_once() {
        let stopping = SystemTime::UNIX_EPOCH;
        let went = stopping + Duration::from_secs(1);
        for before in [
            Outcome::Shutdown(ShutdownState::Draining),
            Outcome::TimedOut(Duration::from_secs(5)),
        ] {
            let monitor = Monitor::new();
            monitor.observe(Outcome::Responsive, stopping);
            monitor.observe(before, stopping);
            monitor.observe(Outcome::WentAway, went);
            assert_eq!(*monitor.sender.borrow(), State::Unreachable { since: went });
            assert!(monitor.claim_absence());
            assert!(!monitor.outwait_absence(), "nothing waits for it");
        }
    }

    /// One that crashes whenever it is back would otherwise begin another
    /// silence each time, and nobody would hear of it.
    #[test]
    fn a_daemon_that_keeps_going_away_is_silent_about_it_once() {
        let monitor = Monitor::new();
        let now = SystemTime::now();
        monitor.observe(Outcome::Responsive, now);
        monitor.observe(Outcome::WentAway, now);
        monitor.over();
        monitor.observe(Outcome::Responsive, now);
        monitor.observe(Outcome::WentAway, now);
        assert_eq!(*monitor.sender.borrow(), State::Unreachable { since: now });

        // A short absence leaves the next what it didn't use.
        let monitor = Monitor::new();
        monitor.observe(Outcome::Responsive, now);
        monitor.observe(Outcome::WentAway, now);
        monitor.observe(Outcome::Responsive, now);
        monitor.observe(Outcome::WentAway, now);
        assert_eq!(*monitor.sender.borrow(), State::Away { since: now });
        let absence = monitor.absence_lasts().unwrap();
        assert!(absence.quiet_until < absence.until);
    }

    /// What waits for a daemon that went away goes on once another answers,
    /// and fails once none does.
    #[test]
    fn waiting_out_an_absence_ends_with_it() {
        let now = SystemTime::now();
        for back in [true, false] {
            let monitor = Monitor::new();
            monitor.observe(Outcome::Responsive, now);
            assert!(!monitor.outwait_absence(), "it is there");
            monitor.observe(Outcome::WentAway, now);
            std::thread::scope(|scope| {
                let waiting = scope.spawn(|| monitor.outwait_absence());
                std::thread::sleep(Duration::from_millis(50));
                assert!(!waiting.is_finished());
                if back {
                    monitor.observe(Outcome::Responsive, now);
                } else {
                    monitor.mention_absence();
                }
                assert_eq!(waiting.join().unwrap(), back);
            });
        }
    }
    #[test]
    fn decoded_mismatch_persists_through_disconnect_and_clears_on_compatible_reply() {
        let monitor = Monitor::new();
        let first = SystemTime::UNIX_EPOCH + Duration::from_secs(10);
        let version = crate::terminal_ipc::PROTOCOL_VERSION + 1;
        let mismatch: Result<(), _> = Err(ControlError::UnsupportedVersion { actual: version });
        let previous_daemon_reply = monitor.begin();
        monitor.observe(control_outcome(&mismatch).unwrap(), first);
        monitor.observe_request(Outcome::Responsive, first, previous_daemon_reply);
        let expected = State::Incompatible {
            since: first,
            actual: version,
        };
        assert_eq!(*monitor.sender.borrow(), expected);
        let mut updates = monitor.sender.subscribe();
        for outcome in [
            Outcome::Incompatible(version),
            Outcome::Unreachable,
            Outcome::TimedOut(Duration::from_secs(5)),
        ] {
            monitor.observe(outcome, first + Duration::from_secs(30));
            assert_eq!(*monitor.sender.borrow(), expected);
            assert!(!updates.has_changed().unwrap());
        }
        assert!(replaces_notice(
            &expected,
            "Notification service unavailable: daemon protocol version 99 is unsupported; expected 66"
        ));
        assert!(!replaces_notice(
            &expected,
            "File save failed: Permission denied"
        ));
        assert!(!replaces_notice(
            &expected,
            "Daemon identity changed during native chat attachment"
        ));
        let stale = monitor.begin();
        monitor.observe(Outcome::Responsive, first + Duration::from_secs(31));
        monitor.observe_request(
            Outcome::Incompatible(version),
            first + Duration::from_secs(32),
            stale,
        );
        assert_eq!(*monitor.sender.borrow(), State::Responsive);
        assert!(updates.has_changed().unwrap());
        updates.borrow_and_update();
    }

    #[test]
    fn repeated_timeouts_keep_the_original_since_and_one_transition() {
        let monitor = Monitor::new();
        let mut receiver = monitor.sender.subscribe();
        let first = SystemTime::UNIX_EPOCH + Duration::from_secs(100);
        monitor.observe(Outcome::TimedOut(Duration::from_secs(5)), first);
        assert!(receiver.has_changed().unwrap());
        receiver.borrow_and_update();
        monitor.observe(
            Outcome::TimedOut(Duration::from_secs(5)),
            first + Duration::from_secs(30),
        );
        assert!(!receiver.has_changed().unwrap());
        assert_eq!(
            *monitor.sender.borrow(),
            State::Unresponsive {
                since: first,
                timeout: Duration::from_secs(5),
                disk: false
            }
        );
        monitor.observe(Outcome::Responsive, first + Duration::from_secs(31));
        assert_eq!(*monitor.sender.borrow(), State::Responsive);
    }
    #[test]
    fn a_wait_to_retry_ends_when_the_daemon_returns_and_not_because_it_is_there() {
        let now = SystemTime::UNIX_EPOCH;
        let monitor = Monitor::new();
        monitor.observe(Outcome::Unreachable, now);
        let started = Instant::now();
        std::thread::scope(|scope| {
            let waiting = scope.spawn(|| monitor.wait_to_retry(|| false));
            std::thread::sleep(Duration::from_millis(50));
            assert!(!waiting.is_finished());
            monitor.observe(Outcome::Responsive, now);
        });
        assert!(started.elapsed() < Duration::from_secs(10));

        // Further replies of a daemon that never went away change nothing.
        let started = Instant::now();
        std::thread::scope(|scope| {
            scope.spawn(|| monitor.wait_to_retry(|| false));
            std::thread::sleep(Duration::from_millis(50));
            monitor.observe(Outcome::Responsive, now);
        });
        assert!(started.elapsed() >= delay_while(&State::Responsive));

        monitor.observe(Outcome::Unreachable, now);
        let started = Instant::now();
        monitor.wait_to_retry(|| started.elapsed() > Duration::from_millis(50));
        assert!(started.elapsed() < Duration::from_secs(10));
    }
    #[test]
    fn a_newer_reply_fences_an_older_request_failure() {
        let monitor = Monitor::new();
        let pending = monitor.begin();
        monitor.observe(
            Outcome::TimedOut(Duration::from_secs(5)),
            SystemTime::UNIX_EPOCH,
        );
        monitor.observe(Outcome::Responsive, SystemTime::UNIX_EPOCH);
        monitor.observe_request(Outcome::Unreachable, SystemTime::UNIX_EPOCH, pending);
        assert_eq!(*monitor.sender.borrow(), State::Responsive);
        monitor.observe_request(
            Outcome::TimedOut(Duration::from_secs(20)),
            SystemTime::UNIX_EPOCH,
            monitor.begin(),
        );
        assert!(
            matches!(*monitor.sender.borrow(), State::Unresponsive { timeout, .. } if timeout == Duration::from_secs(20))
        );
    }
    /// Each device's health is its own: a reply from one device neither
    /// fences a request to another nor clears its outage, and a device's
    /// first reply is published, so a window learns it can be reached.
    #[test]
    fn each_device_keeps_its_own_health_and_fences() {
        let devices = Devices {
            observations: Mutex::default(),
            sender: watch::channel(Arc::default()).0,
        };
        let primary = Monitor::new();
        let mut updates = devices.sender.subscribe();
        let studio = DeviceKey::Device("0b7d1f0e-8f5c-4b51-9a4e-3f3f7d2c9a11".parse().unwrap());
        let laptop = DeviceKey::Device("6affbec6-604a-4dab-a8fe-ec78ba8ab341".parse().unwrap());
        let now = SystemTime::UNIX_EPOCH;
        let pending_studio = begin();
        let pending_primary = primary.begin();
        // Replies elsewhere fence neither.
        devices.observe_request(laptop, Outcome::Responsive, now, begin());
        assert!(updates.has_changed().unwrap(), "a first reply is news");
        assert_eq!(
            *updates.borrow_and_update(),
            Arc::new([(laptop, State::Responsive)].into_iter().collect())
        );
        devices.observe_request(studio, Outcome::Unreachable, now, pending_studio);
        primary.observe_request(Outcome::Unreachable, now, pending_primary);
        assert_eq!(*primary.sender.borrow(), State::Unreachable { since: now });
        let states = updates.borrow_and_update().clone();
        assert_eq!(
            states.get(&studio),
            Some(&State::Unreachable { since: now })
        );
        assert_eq!(states.get(&laptop), Some(&State::Responsive));
        // A reply from the studio fences its own older failure.
        let stale = begin();
        devices.observe_request(studio, Outcome::Responsive, now, begin());
        devices.observe_request(studio, Outcome::Unreachable, now, stale);
        assert_eq!(
            updates.borrow_and_update().get(&studio),
            Some(&State::Responsive)
        );
        // Further replies aren't news.
        devices.observe_request(studio, Outcome::Responsive, now, begin());
        assert!(!updates.has_changed().unwrap());
        // A device asked only by requests that failed has nothing to say
        // until one is unavailable.
        let third = DeviceKey::Device("1c9e2f0e-8f5c-4b51-9a4e-3f3f7d2c9a11".parse().unwrap());
        devices.observe_request(third, Outcome::Unreachable, now, begin());
        assert_eq!(
            updates.borrow_and_update().get(&third),
            Some(&State::Unreachable { since: now })
        );
    }
    #[test]
    fn request_write_pressure_is_not_a_daemon_reply_timeout() {
        let local: Result<(), _> = Err(ControlError::Frame(FrameError::Io(io::Error::from(
            io::ErrorKind::WouldBlock,
        ))));
        assert!(control_outcome(&local).is_none());
        let remote: Result<(), _> = Err(ControlError::ReplyTimeout {
            timeout: Duration::from_secs(75),
            error: FrameError::Io(io::Error::from(io::ErrorKind::TimedOut)),
        });
        assert!(
            matches!(control_outcome(&remote), Some(Outcome::TimedOut(timeout)) if timeout == Duration::from_secs(75))
        );
    }
    #[test]
    fn a_silence_is_looked_into_until_it_ends() {
        let monitor = Monitor::new();
        let timed_out = Outcome::TimedOut(Duration::from_secs(5));
        let first = SystemTime::UNIX_EPOCH;
        let later = first + Duration::from_secs(30);
        let state = |since, disk| State::Unresponsive {
            since,
            timeout: Duration::from_secs(5),
            disk,
        };
        assert!(!monitor.claim_silence());
        monitor.observe(timed_out, first);
        assert!(monitor.claim_silence());
        assert!(!monitor.claim_silence(), "one thread looks into it");
        monitor.waits_for_disk(first, true);
        assert_eq!(*monitor.sender.borrow(), state(first, true));
        // Another timeout says nothing of the disk.
        monitor.observe(timed_out, later);
        assert_eq!(*monitor.sender.borrow(), state(first, true));
        // The disk caught up and the daemon still doesn't answer.
        assert_eq!(monitor.silence_lasts(), Some(first));
        monitor.waits_for_disk(first, false);
        assert_eq!(*monitor.sender.borrow(), state(first, false));

        monitor.waits_for_disk(first, true);
        monitor.observe(Outcome::Responsive, later);
        assert_eq!(*monitor.sender.borrow(), State::Responsive);
        assert_eq!(monitor.silence_lasts(), None);
        // What was seen in the last silence says nothing of the next.
        monitor.observe(timed_out, later);
        monitor.waits_for_disk(first, true);
        assert_eq!(*monitor.sender.borrow(), state(later, false));
        assert!(monitor.claim_silence());
    }
    #[test]
    fn a_stop_is_followed_until_the_daemon_ends_or_another_answers() {
        let started = SystemTime::UNIX_EPOCH;
        let later = started + Duration::from_secs(30);
        let refused: Result<(), _> = Err(ControlError::Remote {
            code: crate::terminal::ipc::ProtocolErrorCode::TerminalUnavailable,
            message: crate::terminal_ipc::DAEMON_STOPPING.into(),
            retryable: true,
        });
        let refused = || control_outcome(&refused).unwrap();
        let failed = Outcome::Shutdown(ShutdownState::CleanupFailed { failed_attempts: 3 });
        let stopping = |blocked| State::Stopping {
            since: started,
            blocked,
        };
        let monitor = Monitor::new();
        let state = || monitor.sender.borrow().clone();
        assert!(!monitor.claim_stop());
        monitor.observe(refused(), started);
        assert_eq!(state(), stopping(false));
        assert!(monitor.claim_stop());
        monitor.observe(refused(), later);
        assert!(!monitor.claim_stop(), "one reader follows it");

        // The requests it still answers don't say that it serves again.
        monitor.observe(Outcome::Responsive, later);
        monitor.observe(failed, later);
        assert_eq!(state(), stopping(true));
        // It tries again on its own, and is still stuck until it has ended.
        monitor.observe(Outcome::Shutdown(ShutdownState::Draining), later);
        assert_eq!(state(), stopping(true));
        assert!(monitor.stop_continues());
        monitor.observe(Outcome::Shutdown(ShutdownState::Running), later);
        assert_eq!(state(), State::Responsive);
        assert!(!monitor.stop_continues());

        monitor.observe(refused(), started);
        assert!(monitor.claim_stop());
        monitor.observe(Outcome::Unreachable, later);
        assert!(!monitor.stop_continues());
        monitor.observe(Outcome::Responsive, later);
        assert_eq!(state(), State::Responsive);
    }
    #[test]
    fn an_expired_terminal_list_budget_does_not_change_daemon_health() {
        let result: Result<(), _> = Err(ControlError::TerminalListTimeout);
        assert!(control_outcome(&result).is_none());
    }
    #[test]
    fn terminal_control_transport_failures_are_unreachable() {
        for kind in [
            io::ErrorKind::ConnectionReset,
            io::ErrorKind::BrokenPipe,
            io::ErrorKind::UnexpectedEof,
        ] {
            let result: Result<(), _> =
                Err(ControlError::Frame(FrameError::Io(io::Error::from(kind))));
            assert!(matches!(
                control_outcome(&result),
                Some(Outcome::Unreachable)
            ));
        }
    }
    #[test]
    fn rejected_requests_prove_responsiveness_but_local_failures_do_not() {
        let remote: Result<(), _> = Err(ControlError::Remote {
            code: crate::terminal::ipc::ProtocolErrorCode::InvalidRequest,
            message: "rejected".into(),
            retryable: false,
        });
        assert!(matches!(
            control_outcome(&remote),
            Some(Outcome::Responsive)
        ));
        let local: Result<(), _> = Err(ControlError::Configure(io::Error::other("configuration")));
        assert!(control_outcome(&local).is_none());
    }
    fn daemon_status(shutdown: Option<ShutdownState>) -> DaemonStatus {
        DaemonStatus {
            version: "0.0.0-test".into(),
            startup: crate::terminal::ipc::StartupState::Ready,
            shutdown,
        }
    }
    #[test]
    fn follow_stop_records_unreachable_after_draining_and_exits() {
        let started = SystemTime::UNIX_EPOCH;
        let existing = PathBuf::from("/fixture/existing/daemon.sock");
        let end_errors: [fn() -> ControlError; 3] = [
            || ControlError::ConnectionClosed,
            || ControlError::Connect(io::Error::from(io::ErrorKind::NotFound)),
            || ControlError::Frame(FrameError::Io(io::Error::from(io::ErrorKind::BrokenPipe))),
        ];
        for end_error in end_errors {
            let monitor = Monitor::new();
            monitor.observe(Outcome::Shutdown(ShutdownState::Draining), started);
            assert!(monitor.claim_stop());

            let mut responses = std::collections::VecDeque::from([
                Ok(daemon_status(Some(ShutdownState::Draining))),
                Err(end_error()),
                Ok(daemon_status(Some(ShutdownState::CleanupFailed {
                    failed_attempts: 2,
                }))),
                Err(end_error()),
                Err(end_error()),
            ]);
            let mut inspected = Vec::new();
            let mut pauses = 0usize;
            follow_stop_with(
                &monitor,
                || Ok(existing.clone()),
                |socket| {
                    inspected.push(socket.to_path_buf());
                    responses
                        .pop_front()
                        .expect("loop must exit once the daemon is unreachable")
                },
                || {
                    pauses += 1;
                    match pauses {
                        1 | 2 => assert_eq!(
                            *monitor.sender.borrow(),
                            State::Stopping {
                                since: started,
                                blocked: false,
                            }
                        ),
                        3 | 4 => assert_eq!(
                            *monitor.sender.borrow(),
                            State::Stopping {
                                since: started,
                                blocked: true,
                            }
                        ),
                        _ => panic!("follow_stop must exit once the daemon becomes unreachable"),
                    }
                },
            );

            assert_eq!(inspected.len(), 5);
            assert!(inspected.iter().all(|path| path == &existing));
            assert_eq!(pauses, 4);
            assert!(matches!(
                *monitor.sender.borrow(),
                State::Unreachable { .. }
            ));
            assert!(!monitor.stop_continues());
        }
    }
    #[test]
    fn follow_stop_recovers_when_a_serving_daemon_answers_and_fences_stale_errors() {
        let started = SystemTime::UNIX_EPOCH;
        let existing = PathBuf::from("/fixture/existing/daemon.sock");

        // A replacement daemon reporting Running ends Stopping even when the
        // inspect call itself recorded a transport reply first, as on a local
        // primary socket.
        let monitor = Monitor::new();
        monitor.observe(Outcome::Shutdown(ShutdownState::Draining), started);
        assert!(monitor.claim_stop());
        let mut responses = std::collections::VecDeque::from([
            Ok(daemon_status(Some(ShutdownState::Draining))),
            Ok(daemon_status(Some(ShutdownState::Running))),
        ]);
        let mut pauses = 0usize;
        follow_stop_with(
            &monitor,
            || Ok(existing.clone()),
            |_| {
                let response = responses
                    .pop_front()
                    .expect("loop must exit once a running daemon answers");
                monitor.observe(Outcome::Responsive, started + Duration::from_secs(1));
                response
            },
            || {
                pauses += 1;
                assert_eq!(pauses, 1);
            },
        );
        assert_eq!(pauses, 1);
        assert_eq!(*monitor.sender.borrow(), State::Responsive);
        assert!(!monitor.stop_continues());

        // An older daemon that omits `shutdown` is treated as serving.
        let monitor = Monitor::new();
        monitor.observe(Outcome::Shutdown(ShutdownState::Draining), started);
        assert!(monitor.claim_stop());
        let mut pauses = 0usize;
        follow_stop_with(
            &monitor,
            || Ok(existing.clone()),
            |_| Ok(daemon_status(None)),
            || pauses += 1,
        );
        assert_eq!(pauses, 0);
        assert_eq!(*monitor.sender.borrow(), State::Responsive);
        assert!(!monitor.stop_continues());

        // A stale failure from an in-flight status read must not overwrite a
        // newer responsive reply from a replacement daemon.
        let monitor = Monitor::new();
        monitor.observe(Outcome::Shutdown(ShutdownState::Draining), started);
        assert!(monitor.claim_stop());
        let mut pauses = 0usize;
        follow_stop_with(
            &monitor,
            || Ok(existing.clone()),
            |_| {
                monitor.observe(Outcome::Unreachable, started + Duration::from_secs(1));
                monitor.observe(Outcome::Responsive, started + Duration::from_secs(2));
                Err(ControlError::ConnectionClosed)
            },
            || pauses += 1,
        );
        assert_eq!(pauses, 0);
        assert_eq!(*monitor.sender.borrow(), State::Responsive);
        assert!(!monitor.stop_continues());
    }
    #[test]
    fn follow_stop_exits_on_timeout_and_incompatible_and_keeps_polling_on_refusals() {
        let started = SystemTime::UNIX_EPOCH;
        let existing = PathBuf::from("/fixture/existing/daemon.sock");

        let monitor = Monitor::new();
        monitor.observe(Outcome::Shutdown(ShutdownState::Draining), started);
        assert!(monitor.claim_stop());
        let mut responses = std::collections::VecDeque::from([
            Err(ControlError::Remote {
                code: crate::terminal::ipc::ProtocolErrorCode::TerminalUnavailable,
                message: crate::terminal_ipc::DAEMON_STOPPING.into(),
                retryable: true,
            }),
            Err(ControlError::Remote {
                code: crate::terminal::ipc::ProtocolErrorCode::InvalidRequest,
                message: "rejected".into(),
                retryable: false,
            }),
            Err(ControlError::Configure(io::Error::other("configuration"))),
            Err(ControlError::ReplyTimeout {
                timeout: Duration::from_secs(5),
                error: FrameError::Io(io::Error::from(io::ErrorKind::TimedOut)),
            }),
            Err(ControlError::ReplyTimeout {
                timeout: Duration::from_secs(5),
                error: FrameError::Io(io::Error::from(io::ErrorKind::TimedOut)),
            }),
        ]);
        let mut pauses = 0usize;
        follow_stop_with(
            &monitor,
            || Ok(existing.clone()),
            |_| {
                responses
                    .pop_front()
                    .expect("loop must exit once the daemon times out")
            },
            || {
                pauses += 1;
                assert!(matches!(*monitor.sender.borrow(), State::Stopping { .. }));
            },
        );
        assert_eq!(pauses, 4);
        assert!(matches!(
            *monitor.sender.borrow(),
            State::Unresponsive {
                timeout,
                disk: false,
                ..
            } if timeout == Duration::from_secs(5)
        ));
        assert!(!monitor.stop_continues());

        let monitor = Monitor::new();
        let actual = crate::terminal_ipc::PROTOCOL_VERSION + 1;
        monitor.observe(Outcome::Shutdown(ShutdownState::Draining), started);
        assert!(monitor.claim_stop());
        let mut pauses = 0usize;
        follow_stop_with(
            &monitor,
            || Ok(existing.clone()),
            |_| Err(ControlError::UnsupportedVersion { actual }),
            || pauses += 1,
        );
        assert_eq!(pauses, 0);
        assert!(matches!(
            *monitor.sender.borrow(),
            State::Incompatible {
                actual: observed,
                ..
            } if observed == actual
        ));
        assert!(!monitor.stop_continues());
    }
    /// A stopping remote daemon is polled through its no-start bridge rather
    /// than its autostarting selected socket, and still transitions to
    /// unreachable once the remote daemon exits even though `socket_target`
    /// ignores the primary's no-start socket.
    #[test]
    fn remote_follow_stop_uses_existing_socket_and_transitions_to_unreachable() {
        use std::os::unix::fs::PermissionsExt;
        const CHILD: &str = "CAGENTS_TEST_REMOTE_FOLLOW_STOP";
        if let Some(root) = std::env::var_os(CHILD) {
            let root = PathBuf::from(root);
            let log = root.join("ssh.log");
            crate::device::save(crate::device::Device {
                name: "fixture".into(),
                host: "fixture".into(),
                executable: "cagents".into(),
            })
            .unwrap();
            crate::device::select(Some("fixture")).unwrap();
            let _cleanup = crate::device::Cleanup;

            let selected = crate::terminal::ipc::daemon_socket_path().unwrap();
            let existing = crate::terminal::existing_daemon_socket_path().unwrap();
            assert_ne!(selected, existing);
            assert_eq!(stop_status_socket_path().unwrap(), existing);
            assert_eq!(socket_target(&existing), None);

            observe(
                Target::Primary,
                Outcome::Shutdown(ShutdownState::Draining),
                begin(),
            );
            let deadline = Instant::now() + Duration::from_secs(15);
            while !matches!(current(), State::Unreachable { .. }) {
                assert!(
                    Instant::now() < deadline,
                    "stopping remote daemon never became unreachable: {:?}",
                    current()
                );
                std::thread::sleep(Duration::from_millis(10));
            }

            let ssh_log = std::fs::read_to_string(&log).unwrap();
            let bridges = ssh_log
                .lines()
                .filter(|line| line.contains("daemon bridge"))
                .map(|line| line.contains("--no-start"))
                .collect::<Vec<_>>();
            assert!(
                !bridges.is_empty(),
                "expected follow_stop to query the device bridge"
            );
            assert!(
                bridges.iter().all(|no_start| *no_start),
                "follow_stop used a bridge that starts the remote daemon:\n{ssh_log}"
            );
            return;
        }

        // Short, so the bridges' socket paths fit the Unix socket path budget.
        let directory = tempfile::Builder::new()
            .prefix("fs-")
            .tempdir_in("/var/tmp")
            .unwrap();
        let root = directory.path().canonicalize().unwrap();
        for leaf in ["bin", "home", "runtime", "config", "data", "cache", "state"] {
            let path = root.join(leaf);
            std::fs::create_dir(&path).unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let ssh = root.join("bin/ssh");
        std::fs::write(
            &ssh,
            format!(
                r#"#!/bin/sh
if [ "$1" = -G ]; then echo 'controlmaster auto'; exit 0; fi
printf '%s\n' "$*" >> '{log}'
case " $* " in *" -O "*) exit 0;; esac
case "$*" in
  *--multiplex*) echo "error: unexpected argument '--multiplex' found" >&2; exit 2;;
  *--no-start*) printf 'cagents daemon bridge: started\ncagents daemon bridge: daemon_not_running\n' >&2; exit 69;;
  *) echo 'cagents daemon bridge: started' >&2; exit 1;;
esac
"#,
                log = root.join("ssh.log").display(),
            ),
        )
        .unwrap();
        std::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o700)).unwrap();
        let stdout_path = root.join("stdout");
        let stderr_path = root.join("stderr");
        const TEST: &str = "daemon_health::tests::remote_follow_stop_uses_existing_socket_and_transitions_to_unreachable";
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command
            .args(["--exact", TEST, "--nocapture", "--test-threads=1"])
            .env_clear()
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", root.join("bin").display()),
            )
            .env("HOME", root.join("home"))
            .env("XDG_RUNTIME_DIR", root.join("runtime"))
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("XDG_DATA_HOME", root.join("data"))
            .env("XDG_CACHE_HOME", root.join("cache"))
            .env("XDG_STATE_HOME", root.join("state"))
            .env(CHILD, &root);
        let mut child = command
            .stdin(std::process::Stdio::null())
            .stdout(std::fs::File::create(&stdout_path).unwrap())
            .stderr(std::fs::File::create(&stderr_path).unwrap())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                let stdout = std::fs::read_to_string(&stdout_path).unwrap_or_default();
                let stderr = std::fs::read_to_string(&stderr_path).unwrap_or_default();
                panic!("remote follow_stop child exceeded its bound:\n{stdout}\n{stderr}");
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        let stdout = std::fs::read_to_string(&stdout_path).unwrap();
        let stderr = std::fs::read_to_string(&stderr_path).unwrap();
        assert!(status.success(), "{stdout}\n{stderr}");
        assert!(
            stdout.contains("test result: ok. 1 passed; 0 failed; 0 ignored;"),
            "{stdout}\n{stderr}"
        );
    }
    #[test]
    fn follow_stop_fences_stale_status_replies_after_leaving_stopping() {
        let started = SystemTime::UNIX_EPOCH;
        let later = started + Duration::from_secs(10);
        let existing = PathBuf::from("/fixture/existing/daemon.sock");
        let version = crate::terminal_ipc::PROTOCOL_VERSION + 1;

        // A newer Incompatible mismatch must not be cleared or reverted by an
        // in-flight status reply from the previous daemon.
        for stale in [
            ShutdownState::Running,
            ShutdownState::Draining,
            ShutdownState::CleanupFailed { failed_attempts: 1 },
        ] {
            let monitor = Monitor::new();
            monitor.observe(Outcome::Shutdown(ShutdownState::Draining), started);
            assert!(monitor.claim_stop());
            let mut pauses = 0usize;
            follow_stop_with(
                &monitor,
                || Ok(existing.clone()),
                |_| {
                    monitor.observe(Outcome::Incompatible(version), later);
                    Ok(daemon_status(Some(stale)))
                },
                || pauses += 1,
            );
            assert_eq!(pauses, 0);
            assert_eq!(
                *monitor.sender.borrow(),
                State::Incompatible {
                    since: later,
                    actual: version,
                }
            );
            assert!(!monitor.stop_continues());
        }

        // Once another request has moved through Unreachable to Responsive, a
        // stale Draining or CleanupFailed reply must not revert to Stopping.
        for stale in [
            ShutdownState::Draining,
            ShutdownState::CleanupFailed { failed_attempts: 1 },
        ] {
            let monitor = Monitor::new();
            monitor.observe(Outcome::Shutdown(ShutdownState::Draining), started);
            assert!(monitor.claim_stop());
            let mut pauses = 0usize;
            follow_stop_with(
                &monitor,
                || Ok(existing.clone()),
                |_| {
                    monitor.observe(Outcome::Unreachable, later);
                    monitor.observe(Outcome::Responsive, later + Duration::from_secs(1));
                    Ok(daemon_status(Some(stale)))
                },
                || pauses += 1,
            );
            assert_eq!(pauses, 0);
            assert_eq!(*monitor.sender.borrow(), State::Responsive);
            assert!(!monitor.stop_continues());
        }

        // Once another request has already observed Unreachable, a stale
        // stopping status must not revert to Stopping, whereas a Running
        // daemon still recovers to Responsive.
        for stale in [
            ShutdownState::Draining,
            ShutdownState::CleanupFailed { failed_attempts: 1 },
        ] {
            let monitor = Monitor::new();
            monitor.observe(Outcome::Shutdown(ShutdownState::Draining), started);
            assert!(monitor.claim_stop());
            let mut pauses = 0usize;
            follow_stop_with(
                &monitor,
                || Ok(existing.clone()),
                |_| {
                    monitor.observe(Outcome::Unreachable, later);
                    Ok(daemon_status(Some(stale)))
                },
                || pauses += 1,
            );
            assert_eq!(pauses, 0);
            assert_eq!(
                *monitor.sender.borrow(),
                State::Unreachable { since: later }
            );
            assert!(!monitor.stop_continues());
        }

        let monitor = Monitor::new();
        monitor.observe(Outcome::Shutdown(ShutdownState::Draining), started);
        assert!(monitor.claim_stop());
        let mut pauses = 0usize;
        follow_stop_with(
            &monitor,
            || Ok(existing.clone()),
            |_| {
                monitor.observe(Outcome::Unreachable, later);
                Ok(daemon_status(Some(ShutdownState::Running)))
            },
            || pauses += 1,
        );
        assert_eq!(pauses, 0);
        assert_eq!(*monitor.sender.borrow(), State::Responsive);
        assert!(!monitor.stop_continues());
    }
}
