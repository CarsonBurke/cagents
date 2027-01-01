//! This computer's side of the relay through which its sessions receive and
//! answer mail on the linked devices they use; see
//! [`crate::device_trust::Relay`] and, for the device's side, [`super::relay`].
//!
//! A session that sends to or starts an agent on a device proves itself to
//! that device, which from then on knows it by its peer lineage and keeps the
//! replies and `send parent` mail it gets there for it. This daemon keeps a
//! connection open to each device a person allowed its sessions to use, and
//! the device gives that mail down it as soon as it is left. It is kept here
//! and delivered as a message between this computer's own sessions is; only
//! then is the device told, so mail lost on the way is given again, and mail
//! given twice is kept once. A session's reply goes back to the device at
//! once, so it hears what became of it, or why it could not be sent.
//!
//! A connection that fails is made again after a pause that grows while the
//! device stays out of reach, and at once when a session here reaches the
//! device or its link changes.
//!
//! The same connection keeps the list of the sessions running on the device,
//! which `cagents ls --all` shows; see [`crate::device_trust::RelayWatch`].
//! It is held by the relay alone, so it goes when a person takes the device
//! from the agents here or removes its link, and is never saved.

use super::{AcceptanceError, Delivery, Message, Party, Sent, State};
use crate::{
    agent_execution::{
        Authority, Lineage, Origin,
        mailbox::{MAX_MESSAGE_BYTES, MAX_PENDING, MAX_WAIT_MS, NO_SESSION},
    },
    control::{ControlClient, ControlError, Hangup},
    device_trust::{
        DeviceRelayStatus, DeviceSessions, ElsewhereRow, LinkId, RELAY_WATCH, Relay,
        RelayDirectory, RelayReply, RelayState, RelayWatch, RelayedMail, RowOwner, SECRET_BYTES,
        peer_lineage, plain_line,
    },
    host::{SharedHost, agent_execution::SharedRegistry, device_trust as trust, state::HostLock},
    model::{MessageId, TerminalId},
    terminal_ipc::{ProtocolError, ProtocolErrorCode, capabilities::Capability},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc, Condvar, Mutex, MutexGuard, Weak,
        atomic::{AtomicU64, Ordering},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

/// How long one exchange other than a watch may take.
pub(in crate::host) const REQUEST: Duration = Duration::from_secs(20);
/// The first pause before making a failed connection again, doubled after
/// each failure in a row up to [`LAST_RETRY`].
const FIRST_RETRY: Duration = Duration::from_secs(2);
const LAST_RETRY: Duration = Duration::from_secs(5 * 60);
/// The pause before asking again a device whose daemon predates the relay;
/// a session reaching the device, as after it is updated, asks at once.
pub(in crate::host) const UNSUPPORTED_RETRY: Duration = Duration::from_secs(60 * 60);
/// How soon after an answer that gave its sessions, or no new mail, another
/// such is out of step: a device spaces its lists further apart, and answers
/// no sooner than there is news.
const QUIET: Duration = Duration::from_secs(1);
/// The most bytes the answer about every device's sessions carries, leaving
/// the rest of a frame for its envelope.
const ELSEWHERE_BYTES: usize = crate::terminal_ipc::MAX_FRAME_BYTES / 2;
/// The most of a relayed sender's title kept.
const TITLE_CHARS: usize = 256;
/// The most of a relay failure reason kept for status reporting.
const REASON_CHARS: usize = 256;

/// A relay failure's reason in one plain, short line, so an untrusted peer or
/// a multiline SSH banner cannot bloat what reports it.
pub(in crate::host) fn sanitize_reason(raw: &str) -> String {
    plain_line(raw, REASON_CHARS)
}

/// A relay for each device this computer's sessions may use.
#[derive(Default)]
pub(super) struct Relays {
    state: Mutex<RelaysState>,
}

#[derive(Default)]
struct RelaysState {
    /// Set once the courier stops, after which no relay starts.
    stopped: bool,
    watchers: BTreeMap<String, Watcher>,
}

struct Watcher {
    /// The link it relays by. A device linked again gets another watcher.
    link: LinkId,
    control: Arc<Control>,
    thread: JoinHandle<()>,
}

/// What ends a watcher's pause or connection: being stopped, or asked to
/// connect again at once.
pub(in crate::host) struct Control {
    state: Mutex<ControlState>,
    changed: Condvar,
    /// Monotonic generation bumped whenever a durable cross-device removal
    /// reply is queued for this device. Initialized to `1` (dirty) so a fresh
    /// watcher drains any crash-left rows on its first tick, then skips
    /// scanning SQLite on steady-state ticks once caught up.
    removed_replies_gen: AtomicU64,
}

impl Default for Control {
    fn default() -> Self {
        Self {
            state: Mutex::default(),
            changed: Condvar::new(),
            removed_replies_gen: AtomicU64::new(1),
        }
    }
}

/// Why [`Control::pause_in_state`] returned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::host) enum Pause {
    /// The relay was stopped.
    Stop,
    /// The pause ran its full course.
    TimedOut,
    /// The relay was explicitly asked to connect again at once.
    Woken,
}

/// What a relay holds of the sessions on its device.
#[derive(Clone, Default)]
enum Held {
    /// The device has not listed them over this relay yet.
    #[default]
    Awaited,
    /// The device relays mail but predates listing its sessions.
    Unsupported,
    Listed(Arc<RelayDirectory>),
}

/// One relay as a listing of the devices' sessions finds it.
struct Relayed {
    device: String,
    link: LinkId,
    state: RelayState,
    held: Held,
}

struct ControlState {
    stopped: bool,
    kicked: bool,
    /// Ends the open connection, and with it a watch under way.
    hangup: Option<Hangup>,
    /// Sessions whose mail was left on the device because their local mailbox
    /// was at [`MAX_PENDING`], so delivery freeing room kicks this watcher.
    full: BTreeSet<Lineage>,
    /// Current relay link state reported to `cagents device list` and the UI.
    relay_state: RelayState,
    /// Kept while the connection is made again at once, and dropped with the
    /// relay or once the device is out of reach.
    directory: Held,
}

impl Default for ControlState {
    fn default() -> Self {
        Self {
            stopped: false,
            kicked: false,
            hangup: None,
            full: BTreeSet::new(),
            relay_state: RelayState::Connecting,
            directory: Held::Awaited,
        }
    }
}

impl Control {
    fn state(&self) -> MutexGuard<'_, ControlState> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub(in crate::host) fn stop(&self) {
        let mut state = self.state();
        state.stopped = true;
        state.full.clear();
        state.directory = Held::Awaited;
        if let Some(hangup) = &state.hangup {
            hangup.hang_up();
        }
        self.changed.notify_all();
    }

    /// Makes the connection again at once: now if it is down, and by
    /// ending it if it is open.
    fn kick(&self) {
        let mut state = self.state();
        state.kicked = true;
        state.full.clear();
        state.relay_state = RelayState::Connecting;
        if let Some(hangup) = &state.hangup {
            hangup.hang_up();
        }
        self.changed.notify_all();
    }

    fn removed_replies_gen(&self) -> u64 {
        self.removed_replies_gen.load(Ordering::Acquire)
    }

    /// Marks durable cross-device removal replies dirty and kicks the watcher
    /// so it immediately drains them.
    fn wake_for_removed_reply(&self) {
        self.removed_replies_gen.fetch_add(1, Ordering::AcqRel);
        self.kick();
    }

    pub(in crate::host) fn set_relay_state(&self, relay_state: RelayState) {
        self.state().relay_state = relay_state;
    }

    /// Keeps what the device said of its sessions, unless the relay stopped:
    /// an answer already on its way then is not shown to anyone.
    fn set_directory(&self, directory: Held) {
        let mut state = self.state();
        if !state.stopped {
            state.directory = directory;
        }
    }

    /// The digest of the list held, which the device compares with its own.
    fn seen(&self) -> Option<[u8; 32]> {
        match &self.state().directory {
            Held::Listed(directory) => Some(directory.digest),
            Held::Awaited | Held::Unsupported => None,
        }
    }

    fn set_full(&self, full: BTreeSet<Lineage>) {
        self.state().full = full;
    }

    fn clear_full_and_kick(&self, ready: &BTreeSet<Lineage>) {
        let mut state = self.state();
        let before = state.full.len();
        state.full.retain(|lineage| !ready.contains(lineage));
        if state.full.len() == before {
            return;
        }
        state.kicked = true;
        if let Some(hangup) = &state.hangup {
            hangup.hang_up();
        }
        self.changed.notify_all();
    }

    /// Makes the connection again at once if it is down; an open one stays.
    pub(in crate::host) fn retry(&self) {
        let mut state = self.state();
        if !state.stopped && state.hangup.is_none() {
            state.kicked = true;
            state.relay_state = RelayState::Connecting;
            self.changed.notify_all();
        }
    }

    pub(in crate::host) fn stopped(&self) -> bool {
        self.state().stopped
    }

    pub(in crate::host) fn relay_state(&self) -> RelayState {
        self.state().relay_state.clone()
    }

    /// Takes in that its connection ended, and whether that was to make it
    /// again at once.
    pub(in crate::host) fn ended(&self) -> bool {
        let mut state = self.state();
        state.hangup = None;
        state.full.clear();
        std::mem::take(&mut state.kicked)
    }

    /// Waits `pause`, or until the relay is stopped or asked to connect
    /// again, which has then ended its connection.
    pub(in crate::host) fn rest(&self, pause: Duration) {
        drop(
            self.changed
                .wait_timeout_while(self.state(), pause, |state| !state.stopped && !state.kicked)
                .unwrap_or_else(|p| p.into_inner()),
        );
    }

    /// Records `next_state` unless stopped or already kicked, then waits
    /// `pause` or until kicked.
    pub(in crate::host) fn pause_in_state(&self, pause: Duration, next_state: RelayState) -> Pause {
        let mut state = self.state();
        if state.stopped {
            return Pause::Stop;
        }
        if state.kicked {
            state.kicked = false;
            return Pause::Woken;
        }
        state.relay_state = next_state;
        state.directory = Held::Awaited;
        let (mut state, _) = self
            .changed
            .wait_timeout_while(state, pause, |state| !state.stopped && !state.kicked)
            .unwrap_or_else(|p| p.into_inner());
        if state.stopped {
            state.kicked = false;
            Pause::Stop
        } else if std::mem::take(&mut state.kicked) {
            Pause::Woken
        } else {
            Pause::TimedOut
        }
    }
}

/// The links that allow sessions here to use their devices, unless they can't
/// be read, which is logged.
fn links() -> Option<BTreeMap<String, LinkId>> {
    // A unit test's daemon reaches none of the devices of whoever runs it.
    if cfg!(test) {
        return Some(BTreeMap::new());
    }
    trust::allowed_links()
        .inspect_err(|error| {
            tracing::warn!(%error, "cannot read this computer's device links; mail its sessions get on devices stays there");
        })
        .ok()
}

impl RelaysState {
    /// Relays by each of `links`, by its device, and by no other.
    fn follow(
        &mut self,
        links: BTreeMap<String, LinkId>,
        host: &Weak<HostLock>,
        registry: &SharedRegistry,
    ) {
        if self.stopped {
            return;
        }
        let watchers = &mut self.watchers;
        // One by an old link ends its connection here, before any by a new
        // one starts. Its thread ends by itself; waiting for that could wait
        // on whoever changed the link.
        watchers.retain(|device, watcher| {
            let kept = links.get(device) == Some(&watcher.link) && !watcher.thread.is_finished();
            if !kept {
                watcher.control.stop();
            }
            kept
        });
        for (device, link) in links {
            // A link saved again as it was may now reach a device it could
            // not.
            if let Some(watcher) = watchers.get(&device) {
                watcher.control.retry();
                continue;
            }
            let control = Arc::new(Control::default());
            let (owned, name) = (control.clone(), device.clone());
            let (host, registry) = (host.clone(), registry.clone());
            match std::thread::Builder::new()
                .name("device-mail".into())
                .spawn(move || watch(&name, link, &owned, &host, &registry))
            {
                Ok(thread) => {
                    watchers.insert(
                        device,
                        Watcher {
                            link,
                            control,
                            thread,
                        },
                    );
                }
                Err(error) => {
                    tracing::warn!(%device, %error, "cannot relay mail from the device");
                }
            }
        }
    }
}

impl Relays {
    fn state(&self) -> MutexGuard<'_, RelaysState> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Relays mail from each device a person allows sessions here to use,
    /// at once if it was out of reach, and stops relaying from any other.
    /// Mail is kept in `registry` and delivered by `host`'s courier.
    pub(super) fn follow_links(&self, host: &Weak<HostLock>, registry: &SharedRegistry) {
        if self.state().stopped {
            return;
        }
        let Some(allowed) = links() else { return };
        // Sessions' uses of devices no longer linked are forgotten, so linking
        // one again gives its mail only to sessions that use it again.
        let devices: Vec<String> = allowed.into_keys().collect();
        if let Err(error) = registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .forget_devices_but(&devices)
        {
            tracing::warn!(%error, "cannot forget which sessions used devices no longer linked");
        }
        let mut state = self.state();
        // Read under the lock, so of two changes at once the later is the one
        // followed last.
        if let Some(links) = links() {
            state.follow(links, host, registry);
        }
    }

    /// Makes the connection to `device` again at once.
    pub(super) fn kick(&self, device: &str) {
        if let Some(watcher) = self.state().watchers.get(device) {
            watcher.control.kick();
        }
    }

    /// Marks cross-device removal replies dirty for `device` and kicks its
    /// watcher so it drains them immediately.
    pub(super) fn wake_for_removed_reply(&self, device: &str) {
        if let Some(watcher) = self.state().watchers.get(device) {
            watcher.control.wake_for_removed_reply();
        }
    }

    /// Makes the connection to `device` again at once if it is down; an open
    /// one stays.
    pub(super) fn retry(&self, device: &str) {
        if let Some(watcher) = self.state().watchers.get(device) {
            watcher.control.retry();
        }
    }

    /// Kicks any watcher whose watch excluded a session for a full local
    /// mailbox once that session has dropped below [`MAX_PENDING`].
    pub(super) fn kick_with_room(&self, registry: &SharedRegistry) {
        // Lock order: `RelaysState` -> `ControlState` (both released before
        // touching `registry`), then `registry` alone, then `ControlState` alone.
        let waiting: Vec<(Arc<Control>, BTreeSet<Lineage>)> = {
            let state = self.state();
            state
                .watchers
                .values()
                .filter_map(|watcher| {
                    let full = watcher.control.state().full.clone();
                    (!full.is_empty()).then(|| (watcher.control.clone(), full))
                })
                .collect()
        };
        if waiting.is_empty() {
            return;
        }
        let candidates: BTreeSet<Lineage> = waiting
            .iter()
            .flat_map(|(_, full)| full.iter().copied())
            .collect();
        let ready: BTreeSet<Lineage> = {
            let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
            candidates
                .into_iter()
                .filter(|&lineage| {
                    registry
                        .pending_for(lineage)
                        .is_ok_and(|pending| pending < MAX_PENDING)
                })
                .collect()
        };
        if ready.is_empty() {
            return;
        }
        for (control, _) in waiting {
            control.clear_full_and_kick(&ready);
        }
    }

    /// Current relay link state for each active device watcher, sorted by name.
    pub(super) fn statuses(&self) -> Vec<DeviceRelayStatus> {
        let state = self.state();
        state
            .watchers
            .iter()
            .filter_map(|(device, watcher)| {
                if watcher.thread.is_finished() {
                    return None;
                }
                let control = watcher.control.state();
                (!control.stopped).then(|| DeviceRelayStatus {
                    device: device.clone(),
                    state: control.relay_state.clone(),
                })
            })
            .collect()
    }

    /// Each active relay's state, and what it holds of its device's sessions.
    fn directories(&self) -> Vec<Relayed> {
        let state = self.state();
        state
            .watchers
            .iter()
            .filter_map(|(device, watcher)| {
                let control = watcher.control.state();
                (!control.stopped && !watcher.thread.is_finished()).then(|| Relayed {
                    device: device.clone(),
                    link: watcher.link,
                    state: control.relay_state.clone(),
                    held: control.directory.clone(),
                })
            })
            .collect()
    }

    /// Stops every relay. One still reaching its device, which nothing can
    /// interrupt, ends once it has; it takes no mail after this.
    pub(super) fn stop(&self) {
        let mut state = self.state();
        state.stopped = true;
        for (_, watcher) in std::mem::take(&mut state.watchers) {
            watcher.control.stop();
        }
    }
}

/// Small margin past a shared `.down` expiry so the next retry dials cleanly
/// after the record expires instead of hitting `.down` a millisecond early.
const DOWN_MARGIN: Duration = Duration::from_millis(100);

/// Why a connection to a device ended.
pub(in crate::host) enum Failure {
    /// The device's daemon predates the relay.
    Unsupported,
    /// The device answered with a refusal.
    Refused(ControlError),
    /// A shared SSH `.down` record held this attempt back without dialling,
    /// until `until`.
    HeldDown {
        reason: String,
        until: std::time::SystemTime,
    },
    Failed(String),
}

impl From<ControlError> for Failure {
    fn from(error: ControlError) -> Self {
        Self::Failed(error.to_string())
    }
}

impl From<std::io::Error> for Failure {
    fn from(error: std::io::Error) -> Self {
        Self::Failed(error.to_string())
    }
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unsupported => f.write_str(
                "its cagents predates relaying mail; update it there to receive its mail here",
            ),
            Self::Refused(error) => error.fmt(f),
            Self::HeldDown { reason, .. } | Self::Failed(reason) => f.write_str(reason),
        }
    }
}

fn refusal(error: ProtocolError) -> ControlError {
    ControlError::Remote {
        code: error.code,
        message: error.message,
        retryable: error.retryable,
    }
}

/// What a connection to a device was proved by.
#[derive(Clone, Copy)]
pub(in crate::host) struct Proved {
    link: LinkId,
    /// The peer the device knows this computer as.
    peer: uuid::Uuid,
}

/// A connection to `device`'s daemon, proved as this computer's relay by
/// `deadline`, by `link` alone. That is read before this is called, so one
/// made while the connection is, which may be for another computer, signs
/// nothing here. `connected` gets what ends the connection from another
/// thread, before anything is asked over it.
fn connect(
    device: &str,
    link: LinkId,
    deadline: Instant,
    connected: impl FnOnce(Hangup) -> std::io::Result<()>,
) -> Result<(ControlClient, Proved), Failure> {
    let client = dial(device, deadline, connected)?;
    prove(client, device, link, deadline)
}

/// A connection to `device`'s daemon that proves nothing yet.
pub(in crate::host) fn dial(
    device: &str,
    deadline: Instant,
    connected: impl FnOnce(Hangup) -> std::io::Result<()>,
) -> Result<ControlClient, Failure> {
    let endpoint = crate::device::registry().connect_saved(device)?;
    let socket = endpoint.existing_socket_path()?;
    ControlClient::connect_with_hangup_before(&socket, deadline, connected).map_err(|error| {
        if !matches!(error, ControlError::Connect(_) | ControlError::Configure(_))
            && let Some(until) = endpoint
                .existing_down_until()
                .filter(|&until| until > std::time::SystemTime::now())
        {
            Failure::HeldDown {
                reason: error.to_string(),
                until,
            }
        } else {
            error.into()
        }
    })
}

/// What became of a request to a device: a refusal, which asking again
/// would not change, or a failure to hear back.
pub(in crate::host) fn answered(error: ControlError) -> Failure {
    match error {
        error @ ControlError::Remote { .. } => Failure::Refused(error),
        error => error.into(),
    }
}

/// `client`, a connection to `device`, proved as this computer's relay by
/// `deadline`, by `link` alone. A link this computer no longer allows, or one
/// the device does not know, is refused.
fn prove(
    client: ControlClient,
    device: &str,
    link: LinkId,
    deadline: Instant,
) -> Result<(ControlClient, Proved), Failure> {
    prove_by(client, deadline, |nonce| {
        trust::sign_relay(device, link, nonce)
    })
}

/// `client`, proved by `deadline` as this computer's by what `signs` says.
pub(in crate::host) fn prove_by(
    mut client: ControlClient,
    deadline: Instant,
    signs: impl FnOnce(&[u8; SECRET_BYTES]) -> Result<trust::SignedRelay, ProtocolError>,
) -> Result<(ControlClient, Proved), Failure> {
    let mut proved = None;
    let sign = |nonce: &[u8; SECRET_BYTES]| {
        let trust::SignedRelay { link, peer, proof } = signs(nonce).map_err(refusal)?;
        proved = Some(Proved { link, peer });
        Ok((peer, proof))
    };
    if !client.prove_relay(sign, deadline).map_err(answered)? {
        return Err(Failure::Unsupported);
    }
    let proved = proved.ok_or_else(|| Failure::Failed("the relay was not signed".into()))?;
    Ok((client, proved))
}

/// Keeps a device that answers too often from keeping this computer busy.
#[derive(Default)]
struct Pace {
    /// When it last answered with more or less than new mail.
    last: Option<Instant>,
}

/// What an answer of a device came to here.
#[derive(Clone, Copy, Debug)]
struct Answered {
    /// It gave mail that this computer did not have and now keeps.
    mail: bool,
    /// It listed the device's sessions.
    listed: bool,
}

impl Pace {
    /// How long to leave the device after its answer at `now`. Mail alone
    /// needs no rest: a session here takes only so much of it.
    fn rest(&mut self, now: Instant, answered: Answered) -> Duration {
        if answered.mail && !answered.listed {
            return Duration::ZERO;
        }
        self.last
            .replace(now)
            .filter(|&last| now.saturating_duration_since(last) < QUIET)
            .map_or(Duration::ZERO, |_| QUIET)
    }
}

/// Tracks consecutive connection failures to choose the pause before the next
/// retry, resetting once a connection is proved (unless the watch itself is
/// refused) or on an explicit wake.
#[derive(Default)]
pub(in crate::host) struct Backoff {
    failures: u32,
}

impl Backoff {
    pub(in crate::host) fn next_pause(&mut self) -> Duration {
        let pause = FIRST_RETRY
            .saturating_mul(1 << self.failures.min(8))
            .min(LAST_RETRY);
        self.failures = self.failures.saturating_add(1);
        pause
    }

    /// Pause until a shared `.down` record expires without counting the
    /// skipped attempt as another failure in this watcher's own backoff.
    pub(in crate::host) fn held_down_pause(
        until: std::time::SystemTime,
        now: std::time::SystemTime,
    ) -> Duration {
        until
            .duration_since(now)
            .unwrap_or_default()
            .saturating_add(DOWN_MARGIN)
            .clamp(FIRST_RETRY, LAST_RETRY)
    }

    pub(in crate::host) fn reset(&mut self) {
        self.failures = 0;
    }

    /// Resets backoff when a proved relay loses its transport before a watch
    /// finishes, while letting repeated watch refusals keep backing off.
    pub(in crate::host) fn note_connected_end(&mut self, failure: &Failure) {
        if !matches!(failure, Failure::Refused(_)) {
            self.reset();
        }
    }

    /// Updates the failure count after `pause_in_state` returns; returns
    /// `false` once the relay has stopped.
    pub(in crate::host) fn finish_pause(&mut self, outcome: Pause) -> bool {
        match outcome {
            Pause::Stop => false,
            Pause::TimedOut => true,
            Pause::Woken => {
                self.reset();
                true
            }
        }
    }
}

pub(in crate::host) fn record_hangup(
    control: &Control,
    backoff: &mut Backoff,
    hangup: Hangup,
) -> std::io::Result<()> {
    let mut state = control.state();
    if state.stopped {
        return Err(std::io::Error::other("the relay stopped"));
    }
    // Connecting answers any kick from before; one from now on ends
    // this connection to make it again.
    if std::mem::take(&mut state.kicked) {
        backoff.reset();
    }
    state.hangup = Some(hangup);
    Ok(())
}

/// Relays `device`'s mail by `link` until stopped.
fn watch(
    device: &str,
    link: LinkId,
    control: &Control,
    host: &Weak<HostLock>,
    registry: &SharedRegistry,
) {
    watch_over(
        |deadline, ctrl, backoff| {
            connect(device, link, deadline, |hangup| {
                record_hangup(ctrl, backoff, hangup)
            })
        },
        |pause, next_state| control.pause_in_state(pause, next_state),
        device,
        control,
        host,
        registry,
    );
}

fn watch_over(
    mut open: impl FnMut(Instant, &Control, &mut Backoff) -> Result<(ControlClient, Proved), Failure>,
    mut wait: impl FnMut(Duration, RelayState) -> Pause,
    device: &str,
    control: &Control,
    host: &Weak<HostLock>,
    registry: &SharedRegistry,
) {
    let mut backoff = Backoff::default();
    let mut said = None::<String>;
    let mut strayed = false;
    let mut clean_removed_replies_gen = 0u64;
    loop {
        let connected = open(Instant::now() + REQUEST, control, &mut backoff);
        let mut entered_connected = false;
        let ended = connected.and_then(|(mut client, proved)| {
            entered_connected = true;
            control.set_relay_state(RelayState::Connected);
            if said.take().is_some() {
                tracing::info!(%device, "relaying mail from the device again");
            }
            let mut refused = BTreeSet::new();
            let mut pace = Pace::default();
            while !control.stopped() {
                drain_removed_replies(
                    device,
                    proved,
                    &mut client,
                    control,
                    registry,
                    &mut clean_removed_replies_gen,
                )?;
                if control.stopped() {
                    break;
                }
                let answered = carry(
                    device,
                    proved,
                    &mut client,
                    &mut refused,
                    &mut strayed,
                    control,
                    host,
                    registry,
                )?;
                // Only a device that answers is in reach again: one that
                // refuses each watch is asked ever less often.
                backoff.reset();
                control.rest(pace.rest(Instant::now(), answered));
            }
            Ok(())
        });
        let kicked = control.ended();
        let failure = match ended {
            Err(failure) if !control.stopped() => failure,
            _ => return,
        };
        // Ended to be made again at once, which is no failure.
        if kicked {
            backoff.reset();
            control.set_relay_state(RelayState::Connecting);
            continue;
        }
        // A proved connection that later lost its transport during a watch
        // (including before the 120s `RELAY_WATCH` returned) starts its next
        // backoff from `FIRST_RETRY` instead of ratcheting to `LAST_RETRY`,
        // while repeated watch refusals still back off.
        if entered_connected {
            backoff.note_connected_end(&failure);
        }
        let reason = sanitize_reason(&failure.to_string());
        if said.as_ref() != Some(&reason) {
            tracing::warn!(%device, error = %reason, "cannot relay mail from the device");
            said = Some(reason.clone());
        }
        let (pause, next_state) = match failure {
            Failure::Unsupported => (UNSUPPORTED_RETRY, RelayState::NeedsUpdate),
            Failure::HeldDown { until, .. } => (
                Backoff::held_down_pause(until, std::time::SystemTime::now()),
                RelayState::BackingOff { reason },
            ),
            Failure::Failed(_) | Failure::Refused(_) => {
                (backoff.next_pause(), RelayState::BackingOff { reason })
            }
        };
        // Natural retry wakeups keep `BackingOff` / `NeedsUpdate` until `prove`
        // succeeds, preserving error context and avoiding hourly flicker.
        if !backoff.finish_pause(wait(pause, next_state)) {
            return;
        }
    }
}

/// Sends any durable cross-device removal replies stored on `state = 'read'`
/// messages carried from `device`, clearing each row's `delivery_claim` once
/// the remote device accepts (idempotent under its deterministic `reply_id`)
/// or permanently refuses it, while keeping it intact on transient failures.
///
/// Gated by `control.removed_replies_gen()` against `clean_gen` so steady-state
/// relay ticks perform zero SQLite scans when no new cross-device removal
/// replies have been written.
fn drain_removed_replies(
    device: &str,
    proved: Proved,
    client: &mut ControlClient,
    control: &Control,
    registry: &SharedRegistry,
    clean_gen: &mut u64,
) -> Result<(), Failure> {
    let seen_gen = control.removed_replies_gen();
    if seen_gen == *clean_gen {
        return Ok(());
    }
    let pending = {
        let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        registry
            .pending_device_removal_replies(device)
            .map_err(Failure::Failed)?
    };
    if pending.is_empty() {
        *clean_gen = seen_gen;
        return Ok(());
    }
    if trust::allowed_links().map_err(Failure::Failed)?.get(device) != Some(&proved.link) {
        return Err(Failure::Failed("its link changed".into()));
    }
    let mut all_cleared = true;
    for reply in pending {
        if control.stopped() {
            return Ok(());
        }
        let request = Relay::Reply {
            id: reply.reply_id,
            lineage: reply.lineage,
            title: reply.title,
            reply_to: reply.original_id,
            body: reply.body,
            wait_ms: None,
        };
        match client
            .relay(request, Instant::now() + REQUEST)
            .map_err(answered)
        {
            Ok(Some(RelayReply::Replied { .. })) => {
                registry
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .clear_device_removal_reply(reply.original_id, &reply.claim_blob)
                    .map_err(Failure::Failed)?;
            }
            Ok(Some(_)) => {
                return Err(Failure::Failed("the device answered out of turn".into()));
            }
            Ok(None) => return Err(Failure::Unsupported),
            Err(Failure::Refused(ControlError::Remote {
                code: ProtocolErrorCode::StoreBusy | ProtocolErrorCode::QueueFull,
                message,
                ..
            })) => {
                all_cleared = false;
                tracing::debug!(
                    %device,
                    original = %reply.original_id,
                    error = %message,
                    "deferring cross-device removal reply due to transient remote pressure"
                );
            }
            Err(Failure::Refused(ControlError::Remote {
                code,
                message,
                retryable: true,
            })) => {
                all_cleared = false;
                tracing::debug!(
                    %device,
                    original = %reply.original_id,
                    ?code,
                    error = %message,
                    "deferring cross-device removal reply due to retryable remote refusal"
                );
            }
            Err(Failure::Refused(
                error @ ControlError::Remote {
                    code:
                        ProtocolErrorCode::InvalidRequest
                        | ProtocolErrorCode::PermissionDenied
                        | ProtocolErrorCode::NotAdmitted,
                    retryable: false,
                    ..
                },
            )) => {
                tracing::warn!(
                    %device,
                    original = %reply.original_id,
                    %error,
                    "clearing permanently refused cross-device removal reply"
                );
                registry
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .clear_device_removal_reply(reply.original_id, &reply.claim_blob)
                    .map_err(Failure::Failed)?;
            }
            Err(failure) => return Err(failure),
        }
    }
    if all_cleared {
        *clean_gen = seen_gen;
    }
    Ok(())
}

/// Waits for the mail `device` gives over `client`, keeps it here, and only
/// then tells the device it was kept. `proved` is what `client` was proved
/// by, `refused` the sessions here that take no mail now, and `strayed`
/// whether the device was already said to give mail that is not for here.
fn carry(
    device: &str,
    proved: Proved,
    client: &mut ControlClient,
    refused: &mut BTreeSet<Lineage>,
    strayed: &mut bool,
    control: &Control,
    host: &Weak<HostLock>,
    registry: &SharedRegistry,
) -> Result<Answered, Failure> {
    // A session takes mail again once it has room for it, and once it used
    // the device after this computer forgot it had.
    {
        let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        let mut still = BTreeSet::new();
        let mut full = BTreeSet::new();
        for &lineage in refused.iter() {
            if !registry
                .uses_device(device, lineage)
                .map_err(Failure::Failed)?
            {
                still.insert(lineage);
            } else if registry.pending_for(lineage).map_err(Failure::Failed)? >= MAX_PENDING {
                still.insert(lineage);
                full.insert(lineage);
            }
        }
        *refused = still;
        // Record full lineages while still holding `registry` so a concurrent
        // delivery dropping below `MAX_PENDING` cannot slip between our check
        // and `control.set_full`. Lock order: `registry` -> `ControlState`.
        control.set_full(full);
    }
    // Longer than the device holds a watch, so only a lost connection runs
    // out of time.
    let deadline = Instant::now() + RELAY_WATCH + REQUEST;
    let waiting = refused.iter().copied().collect();
    let answer = if client.supports(Capability::DeviceSessions) {
        let watch = RelayWatch {
            refused: waiting,
            seen: control.seen(),
        };
        client
            .relay_watch(watch, deadline)
            .map(|news| news.map(|news| (RelayReply::Mail(news.mail), news.directory)))
    } else {
        control.set_directory(Held::Unsupported);
        client
            .relay(Relay::Watch { refused: waiting }, deadline)
            .map(|reply| reply.map(|reply| (reply, None)))
    };
    // Clear `full` as soon as the watch returns so local delivery cannot hang
    // up the socket mid-`Acknowledge`; the next `carry` re-populates `full`
    // under `registry` before blocking in a watch again.
    control.set_full(BTreeSet::new());
    let (mail, directory) = match answer.map_err(answered)? {
        Some((RelayReply::Mail(mail), directory)) => (mail, directory),
        Some(_) => return Err(Failure::Failed("the device answered out of turn".into())),
        None => return Err(Failure::Unsupported),
    };
    // The link may have been replaced or taken from the agents here while
    // the answer was on its way.
    if trust::allowed_links().map_err(Failure::Failed)?.get(device) != Some(&proved.link) {
        return Err(Failure::Failed("its link changed".into()));
    }
    let listed = directory.is_some();
    if let Some(directory) = directory {
        control.set_directory(Held::Listed(Arc::new(directory.received())));
    }
    let now = super::super::now();
    let mut taken: BTreeMap<Lineage, Vec<MessageId>> = BTreeMap::new();
    let mut kept = false;
    // One line for each device, however many such messages it gives.
    let mut stray = |lineage: Lineage, id: MessageId, why: &str| {
        if std::mem::replace(strayed, true) {
            tracing::debug!(%device, %lineage, %id, "the device relayed another message {why}");
        } else {
            tracing::warn!(%device, %lineage, %id, "the device relayed a message {why}");
        }
    };
    {
        let mut registry = registry.lock().unwrap_or_else(|p| p.into_inner());
        for mail in mail {
            let (lineage, id) = (mail.lineage, mail.id);
            if refused.contains(&lineage) {
                continue;
            }
            // A device gives mail only to the sessions here that used it.
            if !registry
                .uses_device(device, lineage)
                .map_err(Failure::Failed)?
            {
                stray(
                    lineage,
                    id,
                    "for a session here that never used it; it stays there",
                );
                refused.insert(lineage);
                continue;
            }
            let Some(mut message) = message(mail, proved.peer, device, now) else {
                // The device keeps only what a message may be, so this is a
                // device out of step with this computer; it is let go rather
                // than given again forever.
                stray(lineage, id, "this computer cannot keep");
                taken.entry(lineage).or_default().push(id);
                continue;
            };
            // It answers nothing here but what its recipient asked its
            // sender, as a reply its recipient waits on is recorded.
            if let Some(reply_to) = message.reply_to
                && registry
                    .asked_otherwise(reply_to, lineage, message.from.lineage)
                    .map_err(Failure::Failed)?
            {
                message.reply_to = None;
            }
            match registry.keep_carried_message(&message, device) {
                Ok(new) => {
                    kept |= new;
                    taken.entry(lineage).or_default().push(id);
                }
                // It waits on the device until the session has room.
                Err(AcceptanceError::MailboxFull(_)) => {
                    refused.insert(lineage);
                }
                Err(error) => return Err(Failure::Failed(error.to_string())),
            }
        }
    }
    if kept && let Some(host) = host.upgrade() {
        super::wake(&host);
    }
    for (lineage, ids) in taken {
        match client
            .relay(
                Relay::Acknowledge { lineage, ids },
                Instant::now() + REQUEST,
            )
            .map_err(answered)?
        {
            Some(RelayReply::Acknowledged) => {}
            _ => return Err(Failure::Failed("the device answered out of turn".into())),
        }
    }
    Ok(Answered { mail: kept, listed })
}

/// `mail` as this computer keeps it, from a session on `device`, whose link
/// names this computer `link`, when it is within what a message may be.
///
/// The sender's lineage is the device's own, which could name a session of
/// this computer: it is kept as derived from `link`, as the device derives
/// the lineage it gives a session of this computer. A sender that is no
/// session there, as a person at its CLI, is given a lineage too: without one
/// it would be this computer's person.
fn message(mail: RelayedMail, link: uuid::Uuid, device: &str, now: u64) -> Option<Message> {
    if mail.body.trim().is_empty()
        || mail.body.len() > MAX_MESSAGE_BYTES
        || mail.body.contains('\0')
    {
        return None;
    }
    let (sender, title) = match mail.sender_lineage {
        Some(sender) => (sender, mail.sender_title),
        None => (NO_SESSION, Some("someone there".to_owned())),
    };
    Some(Message {
        id: mail.id,
        from: Party {
            lineage: Some(peer_lineage(link, sender)),
            // A session of the device, which no session here is.
            session: None,
            title: title.map(|title| title.chars().take(TITLE_CHARS).collect()),
            device: Some(device.to_owned()),
        },
        to: Party {
            lineage: Some(mail.lineage),
            session: None,
            title: None,
            device: None,
        },
        reply_to: mail.reply_to,
        body: mail.body,
        wait_until_ms: mail
            .waiting_ms
            .map(|left| now.saturating_add(left.min(MAX_WAIT_MS))),
        state: State::Pending,
        created_ms: now,
    })
}

/// Who answers relayed mail: this computer's session, as `lineage`.
pub(super) struct Replier {
    pub lineage: Lineage,
    pub session: Option<TerminalId>,
    pub title: Option<String>,
}

fn unreachable_device(device: &str, error: impl std::fmt::Display) -> AcceptanceError {
    AcceptanceError::Invalid(format!(
        "The reply was not delivered: {device}, where the message came from, could not be reached: {error}. Reply again once it can be."
    ))
}

/// `device` was sent a reply and may have kept it.
fn unconfirmed_reply(device: &str, error: impl std::fmt::Display) -> AcceptanceError {
    AcceptanceError::Invalid(format!(
        "It is not known whether the reply arrived: {device}, where the message came from, did not confirm it: {error}. Replying again may repeat it."
    ))
}

/// Why `device` did not take a reply, as its sender reads it.
fn undelivered(device: &str, error: ControlError) -> AcceptanceError {
    match error {
        ControlError::Remote {
            code: ProtocolErrorCode::StoreBusy,
            message,
            ..
        } => AcceptanceError::StoreBusy(format!("{device}: {message}")),
        ControlError::Remote {
            code: ProtocolErrorCode::QueueFull,
            message,
            ..
        } => AcceptanceError::MailboxFull(format!("{device}: {message}")),
        ControlError::Remote { message, .. } => {
            AcceptanceError::Invalid(format!("{device} refused the reply: {message}"))
        }
        error => unreachable_device(device, error),
    }
}

/// How often a reply whose answer was lost is sent again, under the same ID,
/// which the device keeps once.
const REPLY_ATTEMPTS: usize = 2;
/// How long a reply may take to reach its device, within the time its
/// sender's `cagents reply` waits to hear: a sender that stopped listening
/// would send it again as another message.
const REPLY_DEADLINE: Duration = Duration::from_secs(25);
/// The least time worth sending a reply again in.
const REPLY_RETRY_LEFT: Duration = Duration::from_secs(8);

/// A reply the linked device already accepted, awaiting optional local
/// recording of its held-reply window under control admission.
pub(in crate::host) struct RelayedDelivery {
    registry: SharedRegistry,
    delivery: Delivery,
}

impl RelayedDelivery {
    /// Whether this reply waits on an answer and needs a local `messages` row
    /// so the returning answer is held for the sender.
    pub(in crate::host) fn needs_record(&self) -> bool {
        self.delivery.sent.message.wait_until_ms.is_some()
    }

    /// Records the held reply locally (when `wait_until_ms` is set) and
    /// returns the delivery receipt. Call under control admission.
    pub(in crate::host) fn record(self) -> Result<Delivery, AcceptanceError> {
        if self.delivery.sent.message.wait_until_ms.is_some() {
            self.registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .record_relayed_reply(&self.delivery.sent.message)?;
        }
        Ok(self.delivery)
    }

    /// Returns the delivery receipt without writing to SQLite (used when the
    /// daemon is closing after the remote device already accepted the reply).
    pub(in crate::host) fn into_delivery(self) -> Delivery {
        self.delivery
    }
}

/// Carries `body`, `replier`'s answer to `original`, which `device` relayed,
/// back to the device at once, and says how it reaches its recipient there.
pub(super) fn reply(
    registry: &SharedRegistry,
    device: &str,
    replier: Replier,
    original: &Message,
    body: String,
    wait_ms: Option<u64>,
    id: MessageId,
) -> Result<RelayedDelivery, AcceptanceError> {
    let connected = |deadline| {
        let link = trust::relay_link(device).map_err(|error| answered(refusal(error)))?;
        connect(device, link, deadline, |_| Ok(())).map(|(client, _)| client)
    };
    reply_over(
        connected, registry, device, replier, original, body, wait_ms, id,
    )
}

/// [`reply`] over the proved relays to `device` that `connect` makes by the
/// deadline it is given.
#[allow(clippy::too_many_arguments)]
fn reply_over(
    mut connect: impl FnMut(Instant) -> Result<ControlClient, Failure>,
    registry: &SharedRegistry,
    device: &str,
    replier: Replier,
    original: &Message,
    body: String,
    wait_ms: Option<u64>,
    id: MessageId,
) -> Result<RelayedDelivery, AcceptanceError> {
    let request = Relay::Reply {
        id,
        lineage: replier.lineage,
        title: replier.title.clone(),
        reply_to: original.id,
        body: body.clone(),
        wait_ms,
    };
    let deadline = Instant::now() + REPLY_DEADLINE;
    let mut attempt = 0;
    let mut unconfirmed = false;
    let replied = loop {
        attempt += 1;
        let answer = connect(deadline).and_then(|mut client| {
            let answer = client.relay(request.clone(), deadline).map_err(answered);
            unconfirmed |= matches!(answer, Err(Failure::Failed(_)));
            answer
        });
        match answer {
            Err(Failure::Failed(_))
                if attempt < REPLY_ATTEMPTS
                    && deadline.saturating_duration_since(Instant::now()) >= REPLY_RETRY_LEFT => {}
            answer => break answer,
        }
    };
    let (reach, waits) = match replied {
        Ok(Some(RelayReply::Replied { reach, waits })) => (reach.into(), waits),
        Ok(Some(_)) => return Err(unconfirmed_reply(device, "it answered out of turn")),
        Err(failure) if unconfirmed => return Err(unconfirmed_reply(device, failure)),
        Ok(None) => return Err(unreachable_device(device, Failure::Unsupported)),
        Err(Failure::Refused(error)) => return Err(undelivered(device, error)),
        Err(failure) => return Err(unreachable_device(device, failure)),
    };
    Ok(RelayedDelivery {
        registry: registry.clone(),
        delivery: built_delivery(
            id,
            replier,
            original,
            body,
            wait_ms.filter(|_| waits),
            reach,
        ),
    })
}

/// Builds the delivery receipt for reply `id` that the device took.
fn built_delivery(
    id: MessageId,
    replier: Replier,
    original: &Message,
    body: String,
    wait_ms: Option<u64>,
    reach: super::Reach,
) -> Delivery {
    let now = super::super::now();
    let message = Message {
        id,
        from: Party {
            lineage: Some(replier.lineage),
            session: replier.session,
            title: replier.title,
            device: None,
        },
        to: Party {
            lineage: original.from.lineage,
            session: original.from.session,
            title: original.from.title.clone(),
            device: original.from.device.clone(),
        },
        reply_to: Some(original.id),
        body,
        wait_until_ms: wait_ms.map(|wait| now.saturating_add(wait.min(MAX_WAIT_MS))),
        state: State::Delivered,
        created_ms: now,
    };
    Delivery {
        sent: Sent { message, reach },
        recipient: None,
        taken: None,
    }
}

/// Current mail-relay state for each linked device whose agents are allowed.
pub(in crate::host) fn relay_statuses(host: &SharedHost) -> Vec<DeviceRelayStatus> {
    super::courier_handle(host)
        .map(|courier| courier.0.devices.statuses())
        .unwrap_or_default()
}

/// The sessions on each device a person allows sessions here to use, for the
/// session or person `authority` names.
pub(in crate::host) fn elsewhere(
    host: &SharedHost,
    authority: &Authority,
) -> Result<Vec<DeviceSessions>, String> {
    let (origin, _) = super::caller(host, authority)?;
    let caller = match origin {
        Origin::Child { parent } => Some(parent),
        Origin::User | Origin::Browser | Origin::Automation { .. } => None,
    };
    let Some(courier) = super::courier_handle(host) else {
        return Ok(Vec::new());
    };
    let held = courier.0.devices.directories();
    if held.is_empty() {
        return Ok(Vec::new());
    }
    // A relay ends just after its link changes; the link is what counts.
    let allowed = trust::allowed_links()?;
    listed(held, &allowed, caller, &courier.0.registry)
}

/// What `relays` by the `allowed` links hold of their devices' sessions, as
/// `caller` is told it. A session this computer knows as its own is left out:
/// no device speaks for one. The devices share [`ELSEWHERE_BYTES`], so that
/// many full lists still fit an answer, and each says what it had to leave
/// out.
fn listed(
    relays: Vec<Relayed>,
    allowed: &BTreeMap<String, LinkId>,
    caller: Option<Lineage>,
    registry: &SharedRegistry,
) -> Result<Vec<DeviceSessions>, String> {
    let mut devices = Vec::new();
    let mut room = ELSEWHERE_BYTES;
    for (left, relay) in (1..=relays.len()).rev().zip(relays) {
        let Relayed {
            device,
            link,
            state,
            held,
        } = relay;
        if allowed.get(&device) != Some(&link) {
            continue;
        }
        let none = |state| DeviceSessions {
            device: device.clone(),
            state,
            rows: Vec::new(),
            left_out: 0,
        };
        let directory = match (state, held) {
            // Kept while a relay just asked to connect again does.
            (RelayState::Connected | RelayState::Connecting, Held::Listed(directory)) => directory,
            (RelayState::Connected, Held::Unsupported) => {
                devices.push(none(RelayState::NeedsUpdate));
                continue;
            }
            (RelayState::Connected, Held::Awaited) => {
                devices.push(none(RelayState::Connecting));
                continue;
            }
            (state, _) => {
                devices.push(none(state));
                continue;
            }
        };
        let mut rows = Vec::new();
        let mut left_out = directory.left_out;
        {
            let registry = registry.lock().unwrap_or_else(|p| p.into_inner());
            let mut share = room / left;
            for (index, row) in directory.rows.iter().enumerate() {
                if registry.lineage_recorded(row.session)?
                    || registry.lineage_recorded(row.lineage.0)?
                {
                    continue;
                }
                // The first come first, as the device ranked them.
                let bytes = row.encoded_bound();
                if bytes > share {
                    let cut = directory.rows.len() - index;
                    left_out = left_out.saturating_add(u32::try_from(cut).unwrap_or(u32::MAX));
                    break;
                }
                share -= bytes;
                room -= bytes;
                let yours = matches!(row.owner, RowOwner::Yours(owner) if Some(owner) == caller);
                rows.push(ElsewhereRow {
                    row: row.clone(),
                    yours,
                });
            }
        }
        devices.push(DeviceSessions {
            rows,
            left_out,
            ..none(RelayState::Connected)
        });
    }
    Ok(devices)
}

/// Relays mail from each device a person allows sessions here to use, as
/// after a link changed.
pub(in crate::host) fn links_changed(host: &SharedHost) {
    if let Some(courier) = super::courier_handle(host) {
        courier
            .0
            .devices
            .follow_links(&courier.0.host, &courier.0.registry);
    }
}

/// Wakes the relay watcher for `device` so it immediately drains any newly
/// queued cross-device removal reply.
pub(super) fn wake_reply(host: &SharedHost, device: &str) {
    if let Some(courier) = super::courier_handle(host) {
        courier.0.devices.wake_for_removed_reply(device);
    }
}

/// Records that this computer's session of `lineage` proved itself to
/// `device`, which keeps the mail it gets there for it, and makes the
/// connection to the device again at once if it is down.
pub(in crate::host) fn reached(host: &SharedHost, device: &str, lineage: Lineage) {
    crate::host::automations::prompts::device_reached(host, device);
    let noted = super::registry(host)
        .map_err(|error| error.to_string())
        .and_then(|registry| {
            registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .note_device_lineage(device, lineage)
        });
    match noted {
        // The open watch may leave out the session's mail, as for a session
        // that had not used the device: it is asked again.
        Ok(true) => {
            if let Some(courier) = super::courier_handle(host) {
                courier.0.devices.kick(device);
            }
        }
        // The session was already known to use the device, so an open relay
        // already carries its mail; a downed one reconnects at once.
        Ok(false) => {
            if let Some(courier) = super::courier_handle(host) {
                courier.0.devices.retry(device);
            }
        }
        Err(error) => {
            tracing::warn!(%device, %error, "cannot record that a session used the device; its mail there stays there");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        agent_execution::mailbox::Reach,
        device_trust::{DirectoryRow, LinkKey, Request, RowState},
        host::{
            agent_execution::{
                mailbox::{Authority, Courier, Handoff, Outgoing, To, hand, message_run, to_agent},
                tests::{
                    confirmed_conversation, eventually, fixture, fixture_after_a_reboot, isolated,
                    settled,
                },
            },
            client::serve_fixture_user,
            model::Registry,
        },
        model::{AgentId, CardId, RunId},
        workspace_model::ModelEdit,
    };
    use std::os::unix::net::UnixStream;

    /// A connection to `host`, as a device's bridge would give this daemon.
    fn device_connection(host: &SharedHost, client: u64) -> ControlClient {
        let (stream, peer) = UnixStream::pair().unwrap();
        let host = host.clone();
        std::thread::spawn(move || serve_fixture_user(peer, client, host));
        ControlClient::from_stream(stream).unwrap()
    }

    fn relay(host: &SharedHost, client: u64) -> (ControlClient, Proved) {
        match prove(
            device_connection(host, client),
            "desktop",
            trust::relay_link("desktop").unwrap(),
            Instant::now() + REQUEST,
        ) {
            Ok(proved) => proved,
            Err(failure) => panic!("the relay proves itself: {failure}"),
        }
    }

    fn link(key: u8) -> LinkId {
        LinkId::of(uuid::Uuid::nil(), &LinkKey::from_bytes([key; SECRET_BYTES]))
    }

    fn mail(from: Lineage, to: Lineage, wait_until_ms: Option<u64>, body: &str) -> Message {
        let party = |lineage| Party {
            lineage: Some(lineage),
            session: None,
            title: None,
            device: None,
        };
        Message {
            id: MessageId::new(),
            from: Party {
                title: Some("Device \"session\"".into()),
                ..party(from)
            },
            to: party(to),
            reply_to: None,
            body: body.into(),
            wait_until_ms,
            state: State::Pending,
            created_ms: super::super::super::now(),
        }
    }

    /// Links this computer to the device "desktop" and registers it there as
    /// the returned peer, in the one trust store both read.
    fn link_desktop() -> uuid::Uuid {
        let trust = trust::trust_path().unwrap();
        let (peer, key) = (uuid::Uuid::new_v4(), LinkKey::generate().unwrap());
        for request in [
            Request::RegisterPeer {
                peer,
                label: "laptop".into(),
                key: key.clone(),
            },
            Request::SaveLink {
                device: "desktop".into(),
                peer,
                key,
                agents_allowed: true,
            },
        ] {
            trust::process_at(&trust, request).unwrap();
        }
        peer
    }

    /// One daemon plays the device, and a registry of its own this computer:
    /// both read the one trust store, which links this computer to the
    /// device and registers it there as a peer.
    #[test]
    fn a_devices_mail_for_this_computers_session_is_kept_here_once_and_answered_there() {
        const NAME: &str = "host::agent_execution::mailbox::devices::tests::a_devices_mail_for_this_computers_session_is_kept_here_once_and_answered_there";
        if isolated(NAME).is_some() {
            return;
        }
        let now = super::super::super::now;
        let (device, _, device_registry) = fixture();
        let peer = link_desktop();
        let local: SharedRegistry = Arc::new(Mutex::new(
            Registry::at(&device_registry.with_file_name("here.sqlite3")).unwrap(),
        ));
        let device_registry = super::super::registry(&device).unwrap();

        // Two sessions here proved themselves to the device, and a session
        // there answered one, claiming to answer the other's message, and
        // asked it something while it waits. Mail for a session here that
        // never used the device stays there.
        let (here, there) = (Lineage(TerminalId::new()), Lineage(TerminalId::new()));
        let (other, stranger) = (Lineage(TerminalId::new()), Lineage(TerminalId::new()));
        let others = mail(other, Lineage(TerminalId::new()), None, "Mine");
        local.lock().unwrap().post_message(&others).unwrap();
        for lineage in [here, other, stranger] {
            device_registry
                .lock()
                .unwrap()
                .note_peer_lineage(peer, lineage, peer_lineage(peer, lineage), now())
                .unwrap();
        }
        for lineage in [here, other] {
            local
                .lock()
                .unwrap()
                .note_device_lineage("desktop", lineage)
                .unwrap();
        }
        let linked = peer_lineage(peer, here);
        let mut answer = mail(there, linked, None, "Found it in parse()");
        answer.reply_to = Some(others.id);
        let question = mail(there, linked, Some(now() + 60_000), "Ship it?");
        let unasked = mail(there, peer_lineage(peer, stranger), None, "Not yours");
        for message in [&answer, &question, &unasked] {
            device_registry
                .lock()
                .unwrap()
                .post_message(message)
                .unwrap();
        }

        let (mut client, proved) = relay(&device, 61);
        assert_eq!(proved.peer, peer);
        let host = Arc::downgrade(&device);
        let (mut refused, mut strayed) = (BTreeSet::new(), false);
        let control = Control::default();
        let Ok(answered) = carry(
            "desktop",
            proved,
            &mut client,
            &mut refused,
            &mut strayed,
            &control,
            &host,
            &local,
        ) else {
            panic!("the device answers");
        };
        // The list counts towards the device's pace though new mail came too.
        assert!(answered.mail && answered.listed, "{answered:?}");
        assert!(strayed, "the stranger's mail is said once");
        assert_eq!(refused, BTreeSet::from([stranger]));
        assert!(control.state().full.is_empty());
        let kept = local.lock().unwrap().deliverable_to(here, now()).unwrap();
        assert_eq!(
            kept.iter().map(|message| message.id).collect::<Vec<_>>(),
            [answer.id, question.id]
        );
        let kept_answer = &kept[0];
        // Given again, it is not new, so it doesn't spare the device a rest.
        let again = local
            .lock()
            .unwrap()
            .keep_carried_message(kept_answer, "desktop");
        assert!(!again.unwrap());
        assert_eq!(kept_answer.from.device.as_deref(), Some("desktop"));
        assert_eq!(kept_answer.from.lineage, Some(peer_lineage(peer, there)));
        assert_eq!(
            kept_answer.from.title.as_deref(),
            Some("Device \"session\"")
        );
        assert_eq!(kept_answer.body, answer.body);
        assert_eq!(kept_answer.reply_to, None, "it answers no one else's");
        assert_eq!(
            local
                .lock()
                .unwrap()
                .carried_from(kept_answer.id)
                .unwrap()
                .as_deref(),
            Some("desktop")
        );
        assert!(kept[1].wait_until_ms.is_some(), "the asker still waits");
        let frame = crate::agent_execution::mailbox::frame(kept_answer, now());
        assert!(frame.contains("; sent from desktop]"), "{frame}");
        // The device was told, so nothing is given twice, and the stranger's
        // mail waits there.
        let left = device_registry
            .lock()
            .unwrap()
            .relayable(peer, &[], now())
            .unwrap();
        assert_eq!(
            left.iter()
                .map(|(_, message)| message.id)
                .collect::<Vec<_>>(),
            [unasked.id]
        );

        // The session here answers and waits; its reply goes back to the
        // device at once, from its lineage there, named by the device's
        // label for this computer.
        let replier = || Replier {
            lineage: here,
            session: None,
            title: Some("Lead".into()),
        };
        // Its first connection is lost; it is sent again over another.
        let mut connections = 0;
        let delivery = reply_over(
            |_| {
                connections += 1;
                match connections {
                    1 => Err(Failure::Failed("the connection was lost".into())),
                    _ => Ok(relay(&device, 62).0),
                }
            },
            &local,
            "desktop",
            replier(),
            kept_answer,
            "Thanks, fixing it".into(),
            Some(30_000),
            MessageId::new(),
        )
        .and_then(RelayedDelivery::record)
        .unwrap_or_else(|error| panic!("{error}"));
        assert_eq!(delivery.sent.message.to.lineage, kept_answer.from.lineage);
        assert_eq!(delivery.sent.reach, Reach::Offline);
        // No one there can answer before a session starts, so it does not
        // wait, as between sessions of one computer.
        assert_eq!(delivery.sent.message.wait_until_ms, None);
        let there_now = device_registry
            .lock()
            .unwrap()
            .message(delivery.sent.message.id)
            .unwrap()
            .expect("the device keeps the reply");
        assert_eq!(there_now.from.lineage, Some(linked));
        assert_eq!(there_now.from.device.as_deref(), Some("laptop"));
        assert_eq!(there_now.to.lineage, Some(there));
        assert_eq!(there_now.reply_to, Some(answer.id));

        // One that no connection could take did not arrive; one that was
        // sent, with the answer lost, may have.
        for (sent, says) in [
            (false, "The reply was not delivered"),
            (true, "It is not known whether the reply arrived"),
        ] {
            let mut connections = 0;
            let error = reply_over(
                |_| {
                    connections += 1;
                    if sent && connections == 1 {
                        let (client, _) = relay(&device, 64);
                        client.hangup()?.hang_up();
                        return Ok(client);
                    }
                    Err(Failure::Failed("the device is off".into()))
                },
                &local,
                "desktop",
                replier(),
                kept_answer,
                "Thanks again".into(),
                None,
                MessageId::new(),
            )
            .err()
            .expect("no device took it")
            .to_string();
            assert!(error.contains(says), "{error}");
            assert_eq!(connections, REPLY_ATTEMPTS);
        }

        // A reply its sender waits on is held here for it, as between
        // sessions of one computer.
        let mut waiting = delivery.sent.message.clone();
        waiting.id = MessageId::new();
        waiting.wait_until_ms = Some(now() + 30_000);
        local
            .lock()
            .unwrap()
            .record_relayed_reply(&waiting)
            .unwrap();
        let mut answer_back = mail(there, linked, None, "Great");
        answer_back.reply_to = Some(waiting.id);
        device_registry
            .lock()
            .unwrap()
            .post_message(&answer_back)
            .unwrap();
        assert!(
            carry(
                "desktop",
                proved,
                &mut client,
                &mut refused,
                &mut strayed,
                &control,
                &host,
                &local,
            )
            .is_ok()
        );
        // The first answer listed the device's sessions beside its mail, of
        // which it has none now; one that predates that still gives its mail.
        let digest = RelayDirectory::of(Vec::new()).digest;
        assert_eq!(control.seen(), Some(digest));
        client.forget_capability(Capability::DeviceSessions);
        let later = mail(there, linked, None, "Merged");
        device_registry
            .lock()
            .unwrap()
            .post_message(&later)
            .unwrap();
        assert!(
            carry(
                "desktop",
                proved,
                &mut client,
                &mut refused,
                &mut strayed,
                &control,
                &host,
                &local,
            )
            .is_ok()
        );
        assert!(matches!(control.state().directory, Held::Unsupported));
        assert!(local.lock().unwrap().message(later.id).unwrap().is_some());

        let local = local.lock().unwrap();
        let held = local.message(answer_back.id).unwrap().expect("kept here");
        assert_eq!(held.state, State::Pending);
        assert_eq!(held.reply_to, Some(waiting.id));
        assert!(
            !local
                .deliverable_to(here, now())
                .unwrap()
                .iter()
                .any(|message| message.id == answer_back.id),
            "the answer is held for the waiting session"
        );

        // A device that is not linked is never relayed for.
        assert!(trust::relay_link("elsewhere").is_err());
        assert!(
            prove(
                device_connection(&device, 63),
                "elsewhere",
                proved.link,
                Instant::now() + REQUEST
            )
            .is_err()
        );
    }

    /// Why `answer` was refused as something the asker may not do.
    fn refused_with<T: std::fmt::Debug>(answer: Result<T, ControlError>) -> String {
        let error = answer.unwrap_err();
        assert!(
            matches!(
                error,
                ControlError::Remote {
                    code: ProtocolErrorCode::PermissionDenied,
                    ..
                }
            ),
            "{error}"
        );
        error.to_string()
    }

    /// This computer's links are for its own sessions: a linked computer
    /// learns nothing of the devices behind it, and its relay, which may
    /// list the sessions here, does nothing more.
    #[test]
    fn only_this_computers_own_connections_list_its_devices_sessions() {
        const NAME: &str = "host::agent_execution::mailbox::devices::tests::only_this_computers_own_connections_list_its_devices_sessions";
        if isolated(NAME).is_some() {
            return;
        }
        let (host, _, _) = fixture();
        let trust = trust::trust_path().unwrap();
        let (peer, key) = (uuid::Uuid::new_v4(), LinkKey::generate().unwrap());
        for request in [
            Request::RegisterPeer {
                peer,
                label: "laptop".into(),
                key: key.clone(),
            },
            Request::SaveLink {
                device: "desktop".into(),
                peer,
                key,
                agents_allowed: true,
            },
        ] {
            trust::process_at(&trust, request).unwrap();
        }
        let watch = || RelayWatch {
            refused: Vec::new(),
            seen: None,
        };
        let soon = || Instant::now() + REQUEST;

        let mut person = device_connection(&host, 81);
        assert_eq!(
            person.elsewhere(Authority::default()).unwrap(),
            Some(Vec::new())
        );
        // A connection that proved nothing is told of no session.
        refused_with(person.relay_watch(watch(), soon()));
        // Nor through the first revision, which it lists by too.
        person.forget_capability(Capability::DeviceSessionsV2);
        assert_eq!(
            person.elsewhere(Authority::default()).unwrap(),
            Some(Vec::new())
        );
        refused_with(person.relay_watch(watch(), soon()));
        person.forget_capability(Capability::DeviceSessions);
        assert_eq!(person.elsewhere(Authority::default()).unwrap(), None);
        // Nor is one with a linked session's capability told of any device.
        let mut stranger = device_connection(&host, 82);
        refused_with(stranger.elsewhere(Authority::session("peer-0".into())));
        stranger.forget_capability(Capability::DeviceSessionsV2);
        refused_with(stranger.elsewhere(Authority::session("peer-0".into())));

        let (mut linked, _) = relay(&host, 83);
        let news = linked.relay_watch(watch(), soon()).unwrap().unwrap();
        assert_eq!(news.directory, Some(RelayDirectory::of(Vec::new())));
        // One capability lists both, and the relay is refused the other as it
        // is anything that isn't its own.
        let refused = refused_with(linked.elsewhere(Authority::default()));
        assert!(refused.contains("may do nothing else"), "{refused}");
        refused_with(linked.device_relay_statuses());
        linked.forget_capability(Capability::DeviceSessionsV2);
        let refused = refused_with(linked.elsewhere(Authority::default()));
        assert!(refused.contains("may do nothing else"), "{refused}");
    }

    /// A connection proved for a linked computer's session is refused even
    /// where it presents no capability, as a person here does.
    #[test]
    fn a_linked_computers_session_cannot_list_devices_as_the_person_here() {
        use crate::{
            agent::Provider,
            agent_execution::permission::StatedCeiling,
            device_trust::{Claim, proof},
            terminal_ipc::{ClientRequest, ServerResponse},
        };
        const NAME: &str = "host::agent_execution::mailbox::devices::tests::a_linked_computers_session_cannot_list_devices_as_the_person_here";
        if isolated(NAME).is_some() {
            return;
        }
        let (host, _, _) = fixture();
        let (peer, key) = (uuid::Uuid::new_v4(), LinkKey::generate().unwrap());
        let register = Request::RegisterPeer {
            peer,
            label: "laptop".into(),
            key: key.clone(),
        };
        trust::process_at(&trust::trust_path().unwrap(), register).unwrap();

        let mut session = device_connection(&host, 84);
        let challenge = session.fixture_request(ClientRequest::PeerChallenge);
        let Ok(ServerResponse::PeerChallenge { nonce }) = challenge else {
            panic!("a challenge: {challenge:?}");
        };
        let claim = Claim {
            lineage: Lineage(TerminalId::new()),
            ceiling: StatedCeiling {
                provider: Some(Provider::Claude),
                mode: Some("default".into()),
            },
        };
        let proof = proof(&key, &nonce, peer, &claim);
        let proved =
            session.fixture_request(ClientRequest::PeerAuthenticate { peer, claim, proof });
        assert!(
            matches!(proved, Ok(ServerResponse::PeerAuthenticated { .. })),
            "{proved:?}"
        );
        let refused = refused_with(session.elsewhere(Authority::default()));
        assert!(
            refused.contains("Only this computer's own sessions"),
            "{refused}"
        );
    }

    fn row(session: TerminalId, owner: RowOwner) -> DirectoryRow {
        DirectoryRow {
            session,
            lineage: Lineage(session),
            agent: None,
            run: None,
            name: None,
            provider: Some("claude".into()),
            title: Some("Fix login".into()),
            project: None,
            terminal: false,
            state: RowState::Working,
            owner,
            rest: None,
        }
    }

    fn holding(rows: Vec<DirectoryRow>) -> Held {
        Held::Listed(Arc::new(RelayDirectory::of(rows)))
    }

    /// Taking a device from the agents here ends its relay, and the list
    /// goes with it, even one that was on its way.
    #[test]
    fn a_devices_sessions_go_with_its_relay() {
        let listed = || holding(vec![row(TerminalId::new(), RowOwner::Person)]);
        let control = Control::default();
        control.set_directory(listed());
        // Connecting again at once keeps them.
        control.kick();
        assert!(control.seen().is_some());
        control.state().kicked = false;
        // A device out of reach may have started and ended any since.
        assert_eq!(
            control.pause_in_state(
                Duration::ZERO,
                RelayState::BackingOff {
                    reason: "timeout".into()
                }
            ),
            Pause::TimedOut
        );
        assert_eq!(control.seen(), None);

        control.set_directory(listed());
        control.stop();
        assert_eq!(control.seen(), None);
        control.set_directory(listed());
        assert_eq!(control.seen(), None, "a late answer is dropped");
    }

    #[test]
    fn a_devices_sessions_are_told_of_only_while_agents_may_use_it() {
        let directory = tempfile::tempdir().unwrap();
        let mut registry = Registry::at(&directory.path().join("registry.sqlite3")).unwrap();
        let (caller, other) = (Lineage(TerminalId::new()), Lineage(TerminalId::new()));
        // This computer knows this session as one of its own.
        let local = registry.reserve_terminal_ids().unwrap()[0];
        let registry: SharedRegistry = Arc::new(Mutex::new(registry));
        let (mine, anothers, persons) = (TerminalId::new(), TerminalId::new(), TerminalId::new());
        let relayed = |device: &str, key, state, held| Relayed {
            device: device.into(),
            link: link(key),
            state,
            held,
        };
        let held = || {
            let rows = vec![
                row(mine, RowOwner::Yours(caller)),
                row(anothers, RowOwner::Yours(other)),
                row(persons, RowOwner::Person),
                row(local, RowOwner::Person),
                DirectoryRow {
                    lineage: Lineage(local),
                    ..row(TerminalId::new(), RowOwner::Person)
                },
            ];
            vec![
                relayed("denied", 1, RelayState::Connected, holding(rows.clone())),
                relayed("desktop", 1, RelayState::Connected, holding(rows.clone())),
                relayed("early", 1, RelayState::Connected, Held::Awaited),
                relayed(
                    "lab",
                    1,
                    RelayState::BackingOff {
                        reason: "timeout".into(),
                    },
                    Held::Awaited,
                ),
                relayed("older", 1, RelayState::Connected, Held::Unsupported),
                // Held by the link before the one that stands.
                relayed("replaced", 1, RelayState::Connected, holding(rows)),
            ]
        };
        let mut allowed: BTreeMap<String, LinkId> = ["desktop", "early", "lab", "older"]
            .map(|device| (device.to_owned(), link(1)))
            .into();
        allowed.insert("replaced".into(), link(2));
        let told = listed(held(), &allowed, Some(caller), &registry).unwrap();
        assert_eq!(
            told.iter()
                .map(|device| (device.device.as_str(), device.state.clone()))
                .collect::<Vec<_>>(),
            [
                ("desktop", RelayState::Connected),
                ("early", RelayState::Connecting),
                (
                    "lab",
                    RelayState::BackingOff {
                        reason: "timeout".into()
                    }
                ),
                ("older", RelayState::NeedsUpdate),
            ]
        );
        assert_eq!(
            told[0]
                .rows
                .iter()
                .map(|row| (row.row.session, row.yours))
                .collect::<Vec<_>>(),
            [(mine, true), (anothers, false), (persons, false)]
        );
        // A person owns no agent's agents, and denied devices list nothing.
        let told = listed(held(), &allowed, None, &registry).unwrap();
        assert!(told[0].rows.iter().all(|row| !row.yours));
        assert!(
            listed(held(), &BTreeMap::new(), None, &registry)
                .unwrap()
                .is_empty()
        );
    }

    /// Many devices with full lists still fit one answer, which says how much
    /// of each is missing.
    #[test]
    fn many_devices_sessions_fit_one_answer() {
        let directory = tempfile::tempdir().unwrap();
        let registry: SharedRegistry = Arc::new(Mutex::new(
            Registry::at(&directory.path().join("registry.sqlite3")).unwrap(),
        ));
        let wide = "\u{754c}".repeat(256);
        let full = holding(
            (0..crate::device_trust::MAX_ROWS)
                .map(|_| DirectoryRow {
                    title: Some(wide.clone()),
                    ..row(TerminalId::new(), RowOwner::Person)
                })
                .collect(),
        );
        let few = holding(vec![row(TerminalId::new(), RowOwner::Person)]);
        let relays: Vec<_> = (0..64)
            .map(|number| Relayed {
                device: format!("device-{number:02}"),
                link: link(1),
                state: RelayState::Connected,
                held: if number == 0 {
                    few.clone()
                } else {
                    full.clone()
                },
            })
            .collect();
        let allowed = relays
            .iter()
            .map(|relay| (relay.device.clone(), relay.link))
            .collect();
        let told = listed(relays, &allowed, None, &registry).unwrap();
        assert_eq!((told[0].rows.len(), told[0].left_out), (1, 0));
        for device in &told[1..] {
            assert!(!device.rows.is_empty());
            assert!(device.left_out > 0);
            assert_eq!(
                device.rows.len() + device.left_out as usize,
                crate::device_trust::MAX_ROWS
            );
        }
        let encoded = postcard::to_stdvec(&told).unwrap();
        assert!(encoded.len() < crate::terminal_ipc::MAX_FRAME_BYTES * 3 / 4);
    }

    /// A device may answer at once however often it is asked; one that keeps
    /// the pace, or gives new mail alone, is asked again at once.
    #[test]
    fn a_device_that_answers_too_often_is_left_alone_for_a_while() {
        let start = Instant::now();
        let after = |millis| start + Duration::from_millis(millis);
        let mut pace = Pace::default();
        let nothing = Answered {
            mail: false,
            listed: false,
        };
        let mail = Answered {
            mail: true,
            ..nothing
        };
        let list = Answered {
            listed: true,
            ..nothing
        };
        let both = Answered {
            mail: true,
            listed: true,
        };
        assert_eq!(pace.rest(after(0), list), Duration::ZERO);
        assert_eq!(pace.rest(after(10), mail), Duration::ZERO);
        assert_eq!(pace.rest(after(20), mail), Duration::ZERO);
        assert_eq!(pace.rest(after(2_000), nothing), Duration::ZERO);
        assert_eq!(pace.rest(after(2_010), nothing), QUIET);
        assert_eq!(pace.rest(after(3_010), list), Duration::ZERO);
        // Mail beside a list makes it no less out of step.
        assert_eq!(pace.rest(after(3_020), both), QUIET);
        assert_eq!(pace.rest(after(3_030), mail), Duration::ZERO);
        assert_eq!(pace.rest(after(4_020), both), Duration::ZERO);

        // Stopping the relay ends the rest.
        let control = Control::default();
        control.stop();
        control.rest(Duration::from_secs(60));
        assert!(start.elapsed() < Duration::from_secs(30));
    }

    #[test]
    fn relayed_mail_is_kept_within_a_messages_bounds_and_its_sender_named_for_the_device() {
        let (to, from) = (Lineage(TerminalId::new()), Lineage(TerminalId::new()));
        let link = uuid::Uuid::new_v4();
        let relayed = |body: &str| RelayedMail {
            lineage: to,
            id: MessageId::new(),
            sender_lineage: Some(from),
            sender_title: Some("t".repeat(1000)),
            reply_to: None,
            body: body.into(),
            waiting_ms: Some(u64::MAX),
        };
        let kept = message(relayed("Hi"), link, "desktop", 5).unwrap();
        assert_eq!(kept.from.title.unwrap().chars().count(), TITLE_CHARS);
        assert_eq!(kept.from.lineage, Some(peer_lineage(link, from)));
        assert_eq!(kept.wait_until_ms, Some(5 + MAX_WAIT_MS));
        assert_eq!(kept.to.lineage, Some(to));
        assert!(message(relayed(" "), link, "desktop", 5).is_none());
        assert!(message(relayed("a\0b"), link, "desktop", 5).is_none());
        let long = "x".repeat(MAX_MESSAGE_BYTES + 1);
        assert!(message(relayed(&long), link, "desktop", 5).is_none());
    }

    /// The relay by the old link ends, and one by the new link starts.
    #[test]
    fn a_device_linked_again_is_relayed_by_its_new_link_alone() {
        const NAME: &str = "host::agent_execution::mailbox::devices::tests::a_device_linked_again_is_relayed_by_its_new_link_alone";
        // The relay started here looks for the device among the saved ones.
        if isolated(NAME).is_some() {
            return;
        }
        let directory = tempfile::tempdir().unwrap();
        let registry: SharedRegistry = Arc::new(Mutex::new(
            Registry::at(&directory.path().join("registry.sqlite3")).unwrap(),
        ));
        let relays = Relays::default();
        let (running, ends) = std::sync::mpsc::channel::<()>();
        let first = Arc::new(Control::default());
        first.set_relay_state(RelayState::Connected);
        relays.state().watchers.insert(
            "desktop".into(),
            Watcher {
                link: link(1),
                control: first.clone(),
                thread: std::thread::spawn(move || {
                    let _ = ends.recv();
                }),
            },
        );
        let follow = |links: &[u8]| {
            relays.state().follow(
                links
                    .iter()
                    .map(|&key| ("desktop".to_owned(), link(key)))
                    .collect(),
                &Weak::new(),
                &registry,
            );
        };
        let current = || {
            let state = relays.state();
            let watcher = state.watchers.get("desktop").unwrap();
            (watcher.link, watcher.control.clone())
        };

        // Saved again with the same key, it is the same link.
        follow(&[1]);
        assert!(!first.stopped());
        assert!(Arc::ptr_eq(&current().1, &first));

        follow(&[2]);
        assert!(first.stopped());
        let (by, second) = current();
        assert_eq!(by, link(2));
        assert!(!second.stopped());

        follow(&[]);
        assert!(second.stopped());
        assert!(relays.state().watchers.is_empty());
        drop(running);
    }

    /// A device's name can come to mean another computer while this daemon
    /// runs. Its relay and replies go where the name points now.
    #[test]
    fn a_device_saved_again_for_another_computer_is_reached_there() {
        const NAME: &str = "host::agent_execution::mailbox::devices::tests::a_device_saved_again_for_another_computer_is_reached_there";
        if isolated(NAME).is_some() {
            return;
        }
        // An SSH that writes down where it was sent, and reaches nothing.
        let root = std::path::PathBuf::from(std::env::var_os("CAGENTS_EXECUTION_FIXTURE").unwrap());
        let (ssh, sent) = (root.join("bin/ssh"), root.join("sent"));
        std::fs::write(
            &ssh,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nexit 255\n",
                sent.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&ssh, std::os::unix::fs::PermissionsExt::from_mode(0o700))
            .unwrap();
        let trust = trust::trust_path().unwrap();
        let link_to = |host: &str| {
            crate::device::save(crate::device::Device {
                name: "desktop".into(),
                host: host.into(),
                executable: "cagents".into(),
            })
            .unwrap();
            let (peer, key) = (uuid::Uuid::nil(), LinkKey::generate().unwrap());
            let link = LinkId::of(peer, &key);
            let request = Request::SaveLink {
                device: "desktop".into(),
                peer,
                key,
                agents_allowed: true,
            };
            trust::process_at(&trust, request).unwrap();
            link
        };
        let reach = |link| {
            let reached = connect("desktop", link, Instant::now() + REQUEST, |_| Ok(()));
            assert!(reached.is_err());
            std::fs::read_to_string(&sent).unwrap()
        };

        let sent_first = reach(link_to("first.invalid"));
        assert!(sent_first.contains("first.invalid"), "{sent_first}");
        assert!(!sent_first.contains("second.invalid"), "{sent_first}");

        // The person takes the device out of the file and saves its name for
        // another computer.
        let configuration = crate::device::configuration_path().unwrap();
        std::fs::write(&configuration, r#"{"devices":[]}"#).unwrap();
        let sent_second = reach(link_to("second.invalid"));
        assert!(sent_second.contains("second.invalid"), "{sent_second}");
    }

    /// What a connection gives counts only while the link it was proved by
    /// stands, also when that changes as the answer is awaited.
    #[test]
    fn mail_is_taken_only_by_the_link_that_stands() {
        const NAME: &str = "host::agent_execution::mailbox::devices::tests::mail_is_taken_only_by_the_link_that_stands";
        if isolated(NAME).is_some() {
            return;
        }
        let now = super::super::super::now;
        let (device, _, device_registry) = fixture();
        let trust = trust::trust_path().unwrap();
        let (peer, key) = (uuid::Uuid::new_v4(), LinkKey::generate().unwrap());
        let save = |key: &LinkKey, agents_allowed| {
            let request = Request::SaveLink {
                device: "desktop".into(),
                peer,
                key: key.clone(),
                agents_allowed,
            };
            trust::process_at(&trust, request).unwrap();
        };
        trust::process_at(
            &trust,
            Request::RegisterPeer {
                peer,
                label: "laptop".into(),
                key: key.clone(),
            },
        )
        .unwrap();
        save(&key, true);
        let local: SharedRegistry = Arc::new(Mutex::new(
            Registry::at(&device_registry.with_file_name("here.sqlite3")).unwrap(),
        ));
        let device_registry = super::super::registry(&device).unwrap();
        let here = Lineage(TerminalId::new());
        let linked = peer_lineage(peer, here);
        device_registry
            .lock()
            .unwrap()
            .note_peer_lineage(peer, here, linked, now())
            .unwrap();
        local
            .lock()
            .unwrap()
            .note_device_lineage("desktop", here)
            .unwrap();
        let post = |body| {
            let message = mail(Lineage(TerminalId::new()), linked, None, body);
            device_registry
                .lock()
                .unwrap()
                .post_message(&message)
                .unwrap();
            device.mail_posted().notify();
            message.id
        };
        let kept = |id| local.lock().unwrap().message(id).unwrap().is_some();
        let (mut client, proved) = relay(&device, 71);
        let (control, host) = (Control::default(), Arc::downgrade(&device));
        let mut carried = || {
            carry(
                "desktop",
                proved,
                &mut client,
                &mut BTreeSet::new(),
                &mut false,
                &control,
                &host,
                &local,
            )
            .is_ok()
        };

        // Saved again with the same key, it is the same link.
        save(&key, true);
        let id = post("Merged");
        assert!(carried());
        assert!(kept(id));
        // The list of sessions came too, so the next answer waits for mail.
        assert!(control.seen().is_some());

        let id = std::thread::scope(|scope| {
            let waiting = scope.spawn(&mut carried);
            // Whether or not it asked by now, its answer comes after this.
            std::thread::sleep(Duration::from_millis(50));
            save(&LinkKey::generate().unwrap(), true);
            let id = post("Go on");
            assert!(!waiting.join().unwrap());
            id
        });
        assert!(!kept(id));
        assert!(!carried(), "and none after");
        assert!(!kept(id));
        // Nor does a connection made for the old link, and still open, get
        // anything signed by the new one.
        let still_open = device_connection(&device, 72);
        let Err(refused) = prove(still_open, "desktop", proved.link, Instant::now() + REQUEST)
        else {
            panic!("the new link signed on the old one's connection");
        };
        assert!(
            refused.to_string().contains("desktop was linked again"),
            "{refused}"
        );

        save(&key, false);
        assert!(!carried(), "nor while agents may not use it");
        save(&key, true);
        assert!(carried());
        assert!(kept(id));
    }

    /// A device can leave out which session wrote, and give any title.
    #[test]
    fn relayed_mail_naming_no_session_is_neither_the_persons_nor_cagents_own() {
        let link = uuid::Uuid::new_v4();
        let given = |link, title: Option<&str>| {
            let mail = RelayedMail {
                lineage: Lineage(TerminalId::new()),
                id: MessageId::new(),
                sender_lineage: None,
                sender_title: title.map(str::to_owned),
                reply_to: None,
                body: "Go on".into(),
                waiting_ms: None,
            };
            message(mail, link, "desktop", 5).unwrap()
        };
        for title in [None, Some("cagents"), Some("you")] {
            let kept = given(link, title);
            assert!(!kept.from.is_user() && !kept.from.is_cagents());
            let id = kept.from.short().unwrap();
            assert!(
                crate::agent_execution::mailbox::frame(&kept, 5).starts_with(&format!(
                    "[cagents message from session {id} \"someone there\"; sent from desktop]\n"
                ))
            );
        }
        let sender = given(link, None).from.lineage;
        assert_eq!(sender, given(link, None).from.lineage);
        assert_ne!(sender, given(uuid::Uuid::new_v4(), None).from.lineage);
    }

    /// An agent here whose chat the person closed once nothing ran it, which
    /// leaves its record open, and which can be opened again.
    struct ClosedChat {
        // Dropped first, which stops its thread.
        courier: Courier,
        host: SharedHost,
        registry: SharedRegistry,
        root: std::path::PathBuf,
        agent: AgentId,
        lineage: Lineage,
        /// The run it finished before its chat was closed.
        finished: RunId,
    }

    impl ClosedChat {
        fn new() -> Self {
            let (host, request, path) = fixture();
            let accepted =
                super::super::super::submit(&host, &Authority::default(), request).unwrap();
            let run = settled(&host, accepted.run.id);
            assert_eq!(run.state, crate::agent_execution::State::Succeeded);
            let agent = accepted.agent.id;
            // Its record names the conversation to open again.
            let (chat, _) = confirmed_conversation(&host, &path, &accepted);
            let session = chat.id;
            {
                let registry = super::super::registry(&host).unwrap();
                let mut registry = registry.lock().unwrap();
                let bound = registry.agent(agent).unwrap().session;
                let named = crate::agent_execution::HostedSession::Chat(chat);
                registry.bind_agent(agent, bound.as_ref(), named).unwrap();
            }
            crate::host::finish_chat_shutdown(&host).unwrap();
            drop(host);

            let (host, _, path) = fixture_after_a_reboot();
            let registry = super::super::registry(&host).unwrap();
            let lineage = {
                let mut registry = registry.lock().unwrap();
                registry
                    .apply(&ModelEdit::SeedView {
                        scope: accepted.agent.placement.clone(),
                        panes: Vec::new(),
                        closed: vec![CardId::from_uuid(agent.as_uuid())],
                    })
                    .unwrap();
                let record = registry.agent(agent).unwrap();
                assert!(!record.closed && registry.was_put_away(&record).unwrap());
                let lineage = registry.session_lineage(session).unwrap();
                lineage.unwrap_or(Lineage(session))
            };
            let courier = Courier::start(&host).unwrap();
            courier.wait_for_scan(0);
            Self {
                courier,
                host,
                registry,
                root: path.parent().unwrap().to_owned(),
                agent,
                lineage,
                finished: accepted.run.id,
            }
        }

        fn kept(&self, id: MessageId) -> Message {
            let kept = self.registry.lock().unwrap().message(id).unwrap();
            kept.expect("the message is kept here")
        }

        /// The courier leaves the message waiting and the chat closed, for
        /// the reason a sender is told.
        fn assert_leaves_waiting(&self, id: MessageId) {
            self.courier.wake_and_wait_for_scan();
            let message = self.kept(id);
            let seal = self.host.services().mailbox_seal().unwrap();
            let handed =
                to_agent(&self.host, &self.registry, &seal, &message, false, false).unwrap();
            assert_eq!(
                handed.into_receipt(),
                Some(Handoff::Held {
                    agent: self.agent,
                    reason: "The person closed its conversation; it receives the message once that is open again".into(),
                }),
                "{message:?}"
            );
            assert_eq!(self.kept(id).state, State::Pending, "{message:?}");
            let latest = self.registry.lock().unwrap().latest_agent_run(self.agent);
            assert_eq!(latest.unwrap().id, self.finished, "{message:?}");
            assert_eq!(self.host.lock().unwrap().chats.len(), 0, "{message:?}");
        }

        /// The person writes to the agent from this computer.
        fn person_writes(&self, body: &str) -> MessageId {
            let handed = hand(
                &self.host,
                &Authority::default(),
                Outgoing {
                    to: To::Session(self.agent.to_string()),
                    body: body.into(),
                    wait_ms: None,
                },
            )
            .unwrap();
            let message = handed.delivery.sent.message;
            assert!(message.from.is_user(), "{message:?}");
            message.id
        }

        /// The agent takes the message as a run, which its provider answers.
        fn assert_answers(&self, id: MessageId) {
            let message = self.kept(id);
            let seal = self.host.services().mailbox_seal().unwrap();
            let request = message_run(self.agent, &message, &seal);
            let accepted = || {
                let registry = self.registry.lock().unwrap();
                let origin = registry.agent(self.agent).unwrap().origin;
                registry
                    .previous_agent_acceptance(&origin, &request)
                    .unwrap()
            };
            eventually(|| accepted().is_some(), "the message never became a run");
            let run = settled(&self.host, accepted().unwrap().run.id);
            assert_eq!(
                run.state,
                crate::agent_execution::State::Succeeded,
                "{run:?}"
            );
            assert_eq!(self.kept(id).state, State::Delivered);
        }

        /// The order its provider got the messages numbered `QUEUE_ORDER_`.
        fn order(&self) -> String {
            std::fs::read_to_string(self.root.join("order")).unwrap()
        }
    }

    /// Mail left on a device by no session there, as by a person at its CLI
    /// or cagents itself, or by one of its sessions, is carried here and
    /// waits for a chat the person closed. The person's own message opens
    /// that chat, and what waited goes before it.
    #[test]
    fn a_devices_mail_waits_for_a_closed_chat_until_the_person_writes_to_it() {
        const NAME: &str = "host::agent_execution::mailbox::devices::tests::a_devices_mail_waits_for_a_closed_chat_until_the_person_writes_to_it";
        if isolated(NAME).is_some() {
            return;
        }
        let now = super::super::super::now;
        let closed = ClosedChat::new();
        let peer = link_desktop();
        let device = crate::host::service::test_host();
        device
            .lock()
            .unwrap()
            .install_model(Registry::at(&closed.root.join("device.sqlite3")).unwrap());
        let device_registry = super::super::registry(&device).unwrap();
        let linked = peer_lineage(peer, closed.lineage);
        device_registry
            .lock()
            .unwrap()
            .note_peer_lineage(peer, closed.lineage, linked, now())
            .unwrap();
        // After the courier started, which forgets devices not linked.
        closed
            .registry
            .lock()
            .unwrap()
            .note_device_lineage("desktop", closed.lineage)
            .unwrap();
        let (mut client, link) = relay(&device, 64);

        let there = Lineage(TerminalId::new());
        let session = mail(there, linked, None, "").from;
        let mut waiting = Vec::new();
        for (order, from) in [(1, Party::user()), (2, Party::cagents()), (3, session)] {
            let left = Message {
                from,
                ..mail(there, linked, None, &format!("Go on QUEUE_ORDER_{order}"))
            };
            device_registry.lock().unwrap().post_message(&left).unwrap();
            if let Err(failure) = carry(
                "desktop",
                link,
                &mut client,
                &mut BTreeSet::new(),
                &mut false,
                &Control::default(),
                &Arc::downgrade(&closed.host),
                &closed.registry,
            ) {
                panic!("the mail is carried here: {failure}");
            }
            let kept = closed.kept(left.id);
            assert_eq!(kept.from.device.as_deref(), Some("desktop"));
            assert_eq!(kept.body, left.body);
            waiting.push(left.id);
            for &id in &waiting {
                closed.assert_leaves_waiting(id);
            }
        }

        waiting.push(closed.person_writes("Carry on QUEUE_ORDER_4"));
        for id in waiting {
            closed.assert_answers(id);
        }
        assert_eq!(closed.order(), "1\n2\n3\n4\n");
    }

    #[test]
    fn the_persons_own_message_opens_the_chat_they_closed() {
        const NAME: &str = "host::agent_execution::mailbox::devices::tests::the_persons_own_message_opens_the_chat_they_closed";
        if isolated(NAME).is_some() {
            return;
        }
        let closed = ClosedChat::new();
        let id = closed.person_writes("Carry on QUEUE_ORDER_1");
        closed.assert_answers(id);
        assert_eq!(closed.order(), "1\n");
        assert_eq!(closed.host.lock().unwrap().chats.len(), 1);
    }

    #[test]
    fn a_stopped_relay_starts_no_more_watchers() {
        let relays = Relays::default();
        relays.stop();
        let directory = tempfile::tempdir().unwrap();
        let registry: SharedRegistry = Arc::new(Mutex::new(
            Registry::at(&directory.path().join("registry.sqlite3")).unwrap(),
        ));
        relays.follow_links(&Weak::new(), &registry);
        assert!(relays.state().watchers.is_empty());
    }

    #[test]
    fn kick_with_room_wakes_watcher_once_full_mailbox_drops_below_limit() {
        let directory = tempfile::tempdir().unwrap();
        let registry: SharedRegistry = Arc::new(Mutex::new(
            Registry::at(&directory.path().join("registry.sqlite3")).unwrap(),
        ));
        let full_lineage = Lineage(TerminalId::new());
        let sender = Lineage(TerminalId::new());
        {
            let mut reg = registry.lock().unwrap();
            for index in 0..MAX_PENDING {
                let msg = mail(sender, full_lineage, None, &format!("msg-{index}"));
                reg.post_message(&msg).unwrap();
            }
        }
        let control = Arc::new(Control::default());
        control.set_full(BTreeSet::from([full_lineage]));
        let relays = Relays::default();
        relays.state().watchers.insert(
            "desktop".into(),
            Watcher {
                link: link(1),
                control: control.clone(),
                thread: std::thread::spawn(|| {}),
            },
        );

        // Still at MAX_PENDING: must not kick.
        relays.kick_with_room(&registry);
        assert!(!control.state().kicked);
        assert_eq!(control.state().full, BTreeSet::from([full_lineage]));

        // Read/deliver pending messages so pending drops below MAX_PENDING: must
        // kick and clear the lineage from `full`.
        let _ = registry
            .lock()
            .unwrap()
            .read_messages(
                Some(full_lineage),
                None,
                &crate::agent_execution::mailbox::Inbox {
                    all: false,
                    replies_to: None,
                },
                crate::host::agent_execution::now(),
            )
            .unwrap();
        relays.kick_with_room(&registry);
        assert!(control.state().kicked);
        assert!(control.state().full.is_empty());
    }

    #[test]
    fn relayed_delivery_separates_remote_send_from_local_record() {
        let directory = tempfile::tempdir().unwrap();
        let registry: SharedRegistry = Arc::new(Mutex::new(
            Registry::at(&directory.path().join("registry.sqlite3")).unwrap(),
        ));
        let (replier_lineage, peer_sender) =
            (Lineage(TerminalId::new()), Lineage(TerminalId::new()));
        let original = mail(peer_sender, replier_lineage, None, "Question?");
        let make = |wait_ms| RelayedDelivery {
            registry: registry.clone(),
            delivery: built_delivery(
                MessageId::new(),
                Replier {
                    lineage: replier_lineage,
                    session: None,
                    title: Some("Lead".into()),
                },
                &original,
                "Answer".into(),
                wait_ms,
                super::super::Reach::Conversation,
            ),
        };

        // Skipping record (e.g. closing daemon) writes no SQLite row while keeping
        // the delivery receipt intact.
        let skipped = make(Some(30_000));
        assert!(skipped.needs_record());
        let skipped_id = skipped.delivery.sent.message.id;
        let delivery = skipped.into_delivery();
        assert_eq!(delivery.sent.message.id, skipped_id);
        assert!(delivery.sent.message.wait_until_ms.is_some());
        assert!(
            registry
                .lock()
                .unwrap()
                .message(skipped_id)
                .unwrap()
                .is_none()
        );

        // Recording under open admission writes the held-reply row.
        let recorded = make(Some(30_000));
        let recorded_id = recorded.delivery.sent.message.id;
        let delivery = recorded.record().unwrap();
        assert_eq!(delivery.sent.message.id, recorded_id);
        assert!(
            registry
                .lock()
                .unwrap()
                .message(recorded_id)
                .unwrap()
                .is_some()
        );

        // Non-waiting replies do not require a local write.
        let non_waiting = make(None);
        assert!(!non_waiting.needs_record());
    }

    #[test]
    fn relay_statuses_reports_active_watcher_states_and_skips_stopped() {
        let relays = Relays::default();
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let rx = Arc::new(Mutex::new(rx));
        let spawn_live = |rx: Arc<Mutex<std::sync::mpsc::Receiver<()>>>| {
            std::thread::spawn(move || {
                let _ = rx.lock().unwrap().recv();
            })
        };

        let c_connected = Arc::new(Control::default());
        c_connected.set_relay_state(RelayState::Connected);
        let c_backoff = Arc::new(Control::default());
        c_backoff.set_relay_state(RelayState::BackingOff {
            reason: "timeout".into(),
        });
        let c_update = Arc::new(Control::default());
        c_update.set_relay_state(RelayState::NeedsUpdate);
        let c_stopped = Arc::new(Control::default());
        c_stopped.stop();

        {
            let mut state = relays.state();
            state.watchers.insert(
                "buildbox".into(),
                Watcher {
                    link: link(1),
                    control: c_connected.clone(),
                    thread: spawn_live(rx.clone()),
                },
            );
            state.watchers.insert(
                "lab".into(),
                Watcher {
                    link: link(1),
                    control: c_backoff.clone(),
                    thread: spawn_live(rx.clone()),
                },
            );
            state.watchers.insert(
                "legacy".into(),
                Watcher {
                    link: link(1),
                    control: c_update.clone(),
                    thread: spawn_live(rx.clone()),
                },
            );
            state.watchers.insert(
                "removed".into(),
                Watcher {
                    link: link(1),
                    control: c_stopped,
                    thread: spawn_live(rx.clone()),
                },
            );
        }

        assert_eq!(
            relays.statuses(),
            vec![
                DeviceRelayStatus {
                    device: "buildbox".into(),
                    state: RelayState::Connected,
                },
                DeviceRelayStatus {
                    device: "lab".into(),
                    state: RelayState::BackingOff {
                        reason: "timeout".into(),
                    },
                },
                DeviceRelayStatus {
                    device: "legacy".into(),
                    state: RelayState::NeedsUpdate,
                },
            ]
        );

        // Kicking a watcher transitions it back to Connecting.
        c_backoff.kick();
        assert_eq!(c_backoff.state().relay_state, RelayState::Connecting);

        // If a kick races in before `pause_in_state`, it must not overwrite
        // `Connecting` with the prior failure's state.
        assert_eq!(
            c_backoff.pause_in_state(
                Duration::from_secs(60),
                RelayState::BackingOff {
                    reason: "stale failure".into(),
                },
            ),
            Pause::Woken
        );
        assert_eq!(c_backoff.state().relay_state, RelayState::Connecting);

        drop(tx);
        relays.stop();
    }

    #[test]
    fn reached_wakes_backed_off_relay_for_known_lineage_without_disturbing_open_one() {
        let dir = tempfile::tempdir().unwrap();
        let host = crate::host::service::test_host();
        host.lock()
            .unwrap()
            .install_model(Registry::at(&dir.path().join("registry.sqlite3")).unwrap());
        let courier = Courier::start(&host).unwrap();
        courier.wait_for_scan(0);

        // Record `(device, lineage)` once so later `reached` calls take the
        // `Ok(false)` path from `note_device_lineage`.
        let lineage = Lineage(TerminalId::new());
        assert!(
            super::super::registry(&host)
                .unwrap()
                .lock()
                .unwrap()
                .note_device_lineage("desktop", lineage)
                .unwrap()
        );

        let handle = super::super::courier_handle(&host).unwrap();

        // A downed watcher parked in `LAST_RETRY` backoff wakes immediately.
        let backing_off = Arc::new(Control::default());
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let parked = backing_off.clone();
        let watcher_thread = std::thread::spawn(move || {
            let outcome = parked.pause_in_state(
                LAST_RETRY,
                RelayState::BackingOff {
                    reason: "network down".into(),
                },
            );
            let _ = done_tx.send(outcome);
        });
        handle.0.devices.state().watchers.insert(
            "desktop".into(),
            Watcher {
                link: link(1),
                control: backing_off.clone(),
                thread: watcher_thread,
            },
        );
        eventually(
            || {
                matches!(
                    backing_off.state().relay_state,
                    RelayState::BackingOff { .. }
                )
            },
            "watcher never entered backing-off pause",
        );

        reached(&host, "desktop", lineage);
        let outcome = done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("backed-off watcher should wake immediately on reached()");
        assert_eq!(outcome, Pause::Woken);
        assert_eq!(backing_off.state().relay_state, RelayState::Connecting);
        let watcher = handle.0.devices.state().watchers.remove("desktop").unwrap();
        watcher.thread.join().unwrap();

        // A watcher parked in `UNSUPPORTED_RETRY` (`NeedsUpdate`) also wakes
        // immediately once a returning session reaches the device.
        let needs_update = Arc::new(Control::default());
        let (update_tx, update_rx) = std::sync::mpsc::channel();
        let parked = needs_update.clone();
        let update_thread = std::thread::spawn(move || {
            let outcome = parked.pause_in_state(UNSUPPORTED_RETRY, RelayState::NeedsUpdate);
            let _ = update_tx.send(outcome);
        });
        handle.0.devices.state().watchers.insert(
            "desktop".into(),
            Watcher {
                link: link(1),
                control: needs_update.clone(),
                thread: update_thread,
            },
        );
        eventually(
            || needs_update.state().relay_state == RelayState::NeedsUpdate,
            "watcher never entered needs-update pause",
        );

        reached(&host, "desktop", lineage);
        let outcome = update_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("needs-update watcher should wake immediately on reached()");
        assert_eq!(outcome, Pause::Woken);
        assert_eq!(needs_update.state().relay_state, RelayState::Connecting);
        let watcher = handle.0.devices.state().watchers.remove("desktop").unwrap();
        watcher.thread.join().unwrap();

        // An already-connected watcher holding an active `Hangup` is left
        // undisturbed by `reached` for a known lineage and by `retry()`.
        let (stream, peer) = UnixStream::pair().unwrap();
        let server_host = host.clone();
        let server = std::thread::spawn(move || serve_fixture_user(peer, 91, server_host));
        let mut client = ControlClient::from_stream(stream).unwrap();
        let hangup = client.hangup().unwrap();
        let connected = Arc::new(Control::default());
        {
            let mut state = connected.state();
            state.relay_state = RelayState::Connected;
            state.hangup = Some(hangup);
        }
        let (hold_tx, hold_rx) = std::sync::mpsc::channel::<()>();
        handle.0.devices.state().watchers.insert(
            "desktop".into(),
            Watcher {
                link: link(1),
                control: connected.clone(),
                thread: std::thread::spawn(move || {
                    let _ = hold_rx.recv();
                }),
            },
        );

        reached(&host, "desktop", lineage);
        connected.retry();
        assert!(!connected.state().kicked);
        assert_eq!(connected.state().relay_state, RelayState::Connected);
        assert_eq!(
            client.device_relay_statuses().unwrap(),
            Some(vec![DeviceRelayStatus {
                device: "desktop".into(),
                state: RelayState::Connected,
            }])
        );

        // A brand-new lineage still kicks the open relay so the device's watch
        // stops excluding it.
        let newcomer = Lineage(TerminalId::new());
        reached(&host, "desktop", newcomer);
        assert!(connected.state().kicked);
        assert_eq!(connected.state().relay_state, RelayState::Connecting);
        assert!(client.device_relay_statuses().is_err());

        drop(client);
        drop(hold_tx);
        let watcher = handle.0.devices.state().watchers.remove("desktop").unwrap();
        watcher.control.stop();
        watcher.thread.join().unwrap();
        drop(connected);
        server.join().unwrap();
        drop(courier);
    }

    #[test]
    fn pause_in_state_distinguishes_explicit_wake_from_timeout_and_resets_backoff() {
        let control = Control::default();
        let mut backoff = Backoff::default();

        // Natural timer expiry reports `TimedOut`, preserves `BackingOff`, and
        // keeps escalating the backoff delay up to `LAST_RETRY`.
        assert_eq!(backoff.next_pause(), FIRST_RETRY);
        let timed_out = control.pause_in_state(
            Duration::ZERO,
            RelayState::BackingOff {
                reason: "timeout".into(),
            },
        );
        assert_eq!(timed_out, Pause::TimedOut);
        assert_eq!(
            control.state().relay_state,
            RelayState::BackingOff {
                reason: "timeout".into(),
            }
        );
        assert!(backoff.finish_pause(timed_out));
        assert_eq!(backoff.next_pause(), FIRST_RETRY * 2);

        while backoff.next_pause() < LAST_RETRY {
            assert!(backoff.finish_pause(Pause::TimedOut));
        }
        assert_eq!(backoff.next_pause(), LAST_RETRY);

        // Waking a parked watcher via `retry()` reports `Woken` and resets the
        // backoff so a transient failure after reconnect waits `FIRST_RETRY`.
        let woken_by_retry = std::thread::scope(|scope| {
            let parked = scope.spawn(|| {
                control.pause_in_state(
                    LAST_RETRY,
                    RelayState::BackingOff {
                        reason: "retry-offline".into(),
                    },
                )
            });
            eventually(
                || {
                    control.state().relay_state
                        == RelayState::BackingOff {
                            reason: "retry-offline".into(),
                        }
                },
                "watcher never entered backing-off pause for retry",
            );
            control.retry();
            parked.join().unwrap()
        });
        assert_eq!(woken_by_retry, Pause::Woken);
        assert_eq!(control.state().relay_state, RelayState::Connecting);
        assert!(backoff.finish_pause(woken_by_retry));
        assert_eq!(backoff.next_pause(), FIRST_RETRY);

        // Waking a parked watcher via `kick()` likewise reports `Woken` and
        // resets the backoff.
        while backoff.next_pause() < LAST_RETRY {
            assert!(backoff.finish_pause(Pause::TimedOut));
        }
        let woken_by_kick = std::thread::scope(|scope| {
            let parked = scope.spawn(|| {
                control.pause_in_state(
                    LAST_RETRY,
                    RelayState::BackingOff {
                        reason: "kick-offline".into(),
                    },
                )
            });
            eventually(
                || {
                    control.state().relay_state
                        == RelayState::BackingOff {
                            reason: "kick-offline".into(),
                        }
                },
                "watcher never entered backing-off pause for kick",
            );
            control.kick();
            parked.join().unwrap()
        });
        assert_eq!(woken_by_kick, Pause::Woken);
        assert_eq!(control.state().relay_state, RelayState::Connecting);
        assert!(backoff.finish_pause(woken_by_kick));
        assert_eq!(backoff.next_pause(), FIRST_RETRY);

        // A `retry()` that races in before `pause_in_state` also reports
        // `Woken` without overwriting `Connecting` and resets the backoff.
        while backoff.next_pause() < LAST_RETRY {
            assert!(backoff.finish_pause(Pause::TimedOut));
        }
        control.retry();
        let pre_woken = control.pause_in_state(
            LAST_RETRY,
            RelayState::BackingOff {
                reason: "stale".into(),
            },
        );
        assert_eq!(pre_woken, Pause::Woken);
        assert_eq!(control.state().relay_state, RelayState::Connecting);
        assert!(backoff.finish_pause(pre_woken));
        assert_eq!(backoff.next_pause(), FIRST_RETRY);

        // Stopping a parked watcher reports `Stop` and ends the loop even if
        // `retry()` is called afterwards.
        let stopped = std::thread::scope(|scope| {
            let parked = scope.spawn(|| {
                control.pause_in_state(
                    LAST_RETRY,
                    RelayState::BackingOff {
                        reason: "stop-offline".into(),
                    },
                )
            });
            eventually(
                || {
                    control.state().relay_state
                        == RelayState::BackingOff {
                            reason: "stop-offline".into(),
                        }
                },
                "watcher never entered backing-off pause for stop",
            );
            control.stop();
            parked.join().unwrap()
        });
        assert_eq!(stopped, Pause::Stop);
        assert!(!backoff.finish_pause(stopped));
        control.retry();
        assert_eq!(
            control.pause_in_state(
                LAST_RETRY,
                RelayState::BackingOff {
                    reason: "stopped".into(),
                },
            ),
            Pause::Stop
        );
    }

    #[test]
    fn connected_watch_drop_resets_backoff_and_held_down_does_not_amplify_failures() {
        let now = std::time::SystemTime::now();
        assert_eq!(Backoff::held_down_pause(now, now), FIRST_RETRY);
        assert_eq!(
            Backoff::held_down_pause(now + Duration::from_secs(10), now),
            Duration::from_secs(10) + DOWN_MARGIN
        );
        assert_eq!(
            Backoff::held_down_pause(now + Duration::from_secs(3600), now),
            LAST_RETRY
        );

        let dir = tempfile::tempdir().unwrap();
        let host = crate::host::service::test_host();
        host.lock()
            .unwrap()
            .install_model(Registry::at(&dir.path().join("registry.sqlite3")).unwrap());
        let registry = super::super::registry(&host).unwrap();
        let weak_host = Arc::downgrade(&host);
        let control = Control::default();
        let mut servers = Vec::new();
        let mut open_client = |client_id: u64, drop_stream: bool| {
            let (stream, peer) = UnixStream::pair().unwrap();
            let server_host = host.clone();
            servers.push(std::thread::spawn(move || {
                serve_fixture_user(peer, client_id, server_host);
            }));
            let client = ControlClient::from_stream(stream).unwrap();
            let hangup = client.hangup().unwrap();
            if drop_stream {
                hangup.hang_up();
            }
            (client, hangup)
        };
        let proved = Proved {
            link: link(1),
            peer: uuid::Uuid::nil(),
        };

        let mut attempt = 0u32;
        let mut pauses = Vec::new();

        watch_over(
            |_deadline, ctrl, backoff| {
                attempt += 1;
                match attempt {
                    // 1..=3: ordinary connect failures escalate 2s -> 4s -> 8s.
                    1..=3 => Err(Failure::Failed("unreachable".into())),
                    // 4..=5: cached shared `.down` rejections wait out `.down`
                    // without advancing `backoff.failures` past 3.
                    4..=5 => Err(Failure::HeldDown {
                        reason: "cached down".into(),
                        until: std::time::SystemTime::now() + Duration::from_secs(15),
                    }),
                    // 6..=11: ordinary connect failures continue from failures=3
                    // (16s -> 32s -> 64s -> 128s -> 256s -> LAST_RETRY 300s).
                    6..=11 => Err(Failure::Failed("still unreachable".into())),
                    // 12..=13: connect + prove succeeds (`Connected`), then the
                    // watch stream drops before `RELAY_WATCH` returns -> resets
                    // backoff to `FIRST_RETRY` (2s) every time instead of
                    // ratcheting to `LAST_RETRY`.
                    12..=13 => {
                        let (client, hangup) = open_client(100 + u64::from(attempt), true);
                        record_hangup(ctrl, backoff, hangup).unwrap();
                        Ok((client, proved))
                    }
                    // 14..=15: connect succeeds, then remote refuses the watch
                    // itself (`PermissionDenied` -> `Failure::Refused`) -> keeps
                    // escalating backoff (4s -> 8s).
                    14..=15 => {
                        let (client, hangup) = open_client(100 + u64::from(attempt), false);
                        record_hangup(ctrl, backoff, hangup).unwrap();
                        Ok((client, proved))
                    }
                    _ => unreachable!("test stops after attempt 15"),
                }
            },
            |pause, next_state| {
                let before_pause = control.state().relay_state.clone();
                control.set_relay_state(next_state);
                pauses.push((pause, before_pause));
                if pauses.len() == 15 {
                    Pause::Stop
                } else {
                    Pause::TimedOut
                }
            },
            "desktop",
            &control,
            &weak_host,
            &registry,
        );

        for server in servers {
            server.join().unwrap();
        }

        assert_eq!(attempt, 15);
        assert_eq!(pauses.len(), 15);
        assert_eq!(pauses[0].0, FIRST_RETRY);
        assert_eq!(pauses[1].0, FIRST_RETRY * 2);
        assert_eq!(pauses[2].0, FIRST_RETRY * 4);
        for (pause, _) in &pauses[3..=4] {
            assert!(
                (Duration::from_secs(14)..=Duration::from_secs(16)).contains(pause),
                "unexpected held-down pause: {pause:?}"
            );
        }
        assert_eq!(pauses[5].0, FIRST_RETRY * 8);
        assert_eq!(pauses[6].0, FIRST_RETRY * 16);
        assert_eq!(pauses[7].0, FIRST_RETRY * 32);
        assert_eq!(pauses[8].0, FIRST_RETRY * 64);
        assert_eq!(pauses[9].0, FIRST_RETRY * 128);
        assert_eq!(pauses[10].0, LAST_RETRY);
        assert_eq!(pauses[11], (FIRST_RETRY, RelayState::Connected));
        assert_eq!(pauses[12], (FIRST_RETRY, RelayState::Connected));
        assert_eq!(pauses[13], (FIRST_RETRY * 2, RelayState::Connected));
        assert_eq!(pauses[14], (FIRST_RETRY * 4, RelayState::Connected));
    }

    #[test]
    fn sanitize_reason_strips_escapes_collapses_lines_and_bounds_length() {
        let noisy = "\x1b[31mssh: connect failed\x1b[0m\r\n\tBanner line\x1b]0;title\x07  two\n";
        assert_eq!(
            sanitize_reason(noisy),
            "ssh: connect failed Banner line two"
        );

        let huge = "a".repeat(REASON_CHARS + 50);
        let bounded = sanitize_reason(&huge);
        assert!(bounded.ends_with('…'));
        assert_eq!(bounded.chars().count(), REASON_CHARS + 1);
    }

    #[test]
    fn drain_removed_replies_delivers_idempotently_and_preserves_on_transient_failure() {
        use crate::{
            agent_execution::{Destination, HostedSession, Submit, Update, mailbox::Inbox},
            host::model::{MESSAGE_RUN_KEY, MessageHandoff, removal_reply_id},
            model::ProjectKind,
        };

        const NAME: &str = "host::agent_execution::mailbox::devices::tests::drain_removed_replies_delivers_idempotently_and_preserves_on_transient_failure";
        if isolated(NAME).is_some() {
            return;
        }
        let now = super::super::super::now;
        let (device, request, device_registry_path) = fixture();
        let peer = link_desktop();
        let local: SharedRegistry = Arc::new(Mutex::new(
            Registry::at(&device_registry_path.with_file_name("here-drain.sqlite3")).unwrap(),
        ));
        let device_registry = super::super::registry(&device).unwrap();

        let (here, there) = (Lineage(TerminalId::new()), Lineage(TerminalId::new()));
        let linked = peer_lineage(peer, here);
        device_registry
            .lock()
            .unwrap()
            .note_peer_lineage(peer, here, linked, now())
            .unwrap();
        local
            .lock()
            .unwrap()
            .note_device_lineage("desktop", here)
            .unwrap();

        // Record the original message on the remote device AND carry it locally.
        let orig = mail(there, linked, None, "Check the failing job");
        device_registry.lock().unwrap().post_message(&orig).unwrap();
        let mut carried = orig.clone();
        carried.from.lineage = Some(peer_lineage(peer, there));
        carried.from.device = Some("desktop".into());
        carried.to.lineage = Some(here);

        // Bind a local agent at `here` in a running turn, queue `carried`, and
        // drop its waiting run so `drop_waiting_run` persists the durable blob.
        let agent = {
            let mut reg = local.lock().unwrap();
            let project = device_registry_path.with_file_name("project");
            reg.apply(&ModelEdit::OpenProject {
                repository: project.clone(),
                name: "Service fixture".into(),
                kind: ProjectKind::Folder,
            })
            .unwrap();
            let accepted = reg.submit_agent(&Origin::User, &request, now()).unwrap();
            let recipe = crate::model::LaunchRecipe::shell(project).unwrap();
            let hosted = HostedSession::Chat(crate::chat::Session {
                id: here.0,
                proof: None,
                terminal: None,
                native_continuity: Default::default(),
                owned_codex_listener: None,
                launch: crate::chat::Launch {
                    provider: accepted.agent.spec.provider,
                    recipe,
                    session_id: None,
                    draft_model: None,
                },
            });
            reg.bind_agent(accepted.agent.id, None, hosted.clone())
                .unwrap();
            reg.register_agent_authority(&hosted).unwrap();
            reg.update_agent_run(
                accepted.run.id,
                accepted.run.revision,
                Update::Started {
                    provider_key: "turn".into(),
                },
                now(),
            )
            .unwrap();
            reg.keep_carried_message(&carried, "desktop").unwrap();
            let handoff = reg
                .hand_message_to_agent(
                    carried.id,
                    here.0,
                    &accepted.agent.origin,
                    &Submit {
                        name: None,
                        destination: Destination::Existing(accepted.agent.id),
                        prompt: carried.body.clone(),
                        idempotency_key: format!("{MESSAGE_RUN_KEY}{}", carried.id),
                    },
                    false,
                    now(),
                )
                .unwrap();
            let MessageHandoff::Accepted(queued) = handoff else {
                panic!("expected queued run");
            };
            let outcome = reg
                .drop_waiting_run(
                    accepted.agent.id,
                    queued.run.id,
                    false,
                    "Removed",
                    "Worker",
                    Some("Worker"),
                    Some(here.0),
                    now(),
                )
                .unwrap()
                .expect("removed waiting run");
            assert_eq!(outcome.cross_device_reply.as_deref(), Some("desktop"));
            accepted.agent
        };

        let control = Control::default();
        let mut clean_gen = 0u64;
        // 1. Transient transport disconnect preserves the durable reply blob
        // and leaves the dirty generation unclean so the next tick retries.
        let (mut broken_client, proved) = relay(&device, 81);
        broken_client.hangup().unwrap().hang_up();
        assert!(matches!(
            drain_removed_replies(
                "desktop",
                proved,
                &mut broken_client,
                &control,
                &local,
                &mut clean_gen,
            ),
            Err(Failure::Failed(_))
        ));
        assert_eq!(clean_gen, 0);
        assert_eq!(
            local
                .lock()
                .unwrap()
                .pending_device_removal_replies("desktop")
                .unwrap()
                .len(),
            1
        );

        // 2. Fresh connection delivers the reply under its deterministic ID,
        // clears the local blob, and advances `clean_gen` so steady-state ticks
        // skip SQLite scans until another removal reply is queued.
        let (mut client, proved) = relay(&device, 82);
        let pending_before = local
            .lock()
            .unwrap()
            .pending_device_removal_replies("desktop")
            .unwrap();
        assert_eq!(pending_before.len(), 1);
        assert!(
            drain_removed_replies(
                "desktop",
                proved,
                &mut client,
                &control,
                &local,
                &mut clean_gen,
            )
            .is_ok()
        );
        assert_eq!(clean_gen, control.removed_replies_gen());
        assert!(
            local
                .lock()
                .unwrap()
                .pending_device_removal_replies("desktop")
                .unwrap()
                .is_empty()
        );
        let duplicate = client
            .relay(
                Relay::Reply {
                    id: pending_before[0].reply_id,
                    lineage: pending_before[0].lineage,
                    title: pending_before[0].title.clone(),
                    reply_to: pending_before[0].original_id,
                    body: pending_before[0].body.clone(),
                    wait_ms: None,
                },
                Instant::now() + REQUEST,
            )
            .unwrap();
        assert!(matches!(duplicate, Some(RelayReply::Replied { .. })));
        let remote_replies = device_registry
            .lock()
            .unwrap()
            .peek_messages(
                Some(there),
                &Inbox {
                    all: false,
                    replies_to: Some(orig.id),
                },
            )
            .unwrap();
        assert_eq!(remote_replies.len(), 1);
        let delivered = &remote_replies[0];
        assert_eq!(delivered.id, removal_reply_id(orig.id));
        assert_eq!(delivered.reply_to, Some(orig.id));
        assert_eq!(delivered.to.lineage, Some(there));
        assert!(
            delivered.body.contains("Worker's chat"),
            "{}",
            delivered.body
        );

        // 3. A permanently refused reply (original unknown on remote) is cleared
        // once `wake_for_removed_reply` bumps the dirty generation so the
        // watcher does not retry it forever.
        let unknown = Message {
            id: MessageId::new(),
            from: carried.from.clone(),
            to: carried.to.clone(),
            reply_to: None,
            body: "never existed on remote".into(),
            wait_until_ms: None,
            state: State::Pending,
            created_ms: now(),
        };
        {
            let mut reg = local.lock().unwrap();
            reg.keep_carried_message(&unknown, "desktop").unwrap();
            let handoff = reg
                .hand_message_to_agent(
                    unknown.id,
                    here.0,
                    &agent.origin,
                    &Submit {
                        name: None,
                        destination: Destination::Existing(agent.id),
                        prompt: unknown.body.clone(),
                        idempotency_key: format!("{MESSAGE_RUN_KEY}{}", unknown.id),
                    },
                    false,
                    now(),
                )
                .unwrap();
            let MessageHandoff::Accepted(queued) = handoff else {
                panic!("expected queued run");
            };
            reg.drop_waiting_run(
                agent.id,
                queued.run.id,
                false,
                "Removed",
                "Worker",
                Some("Worker"),
                Some(here.0),
                now(),
            )
            .unwrap()
            .unwrap();
        }
        // Without a dirty bump, steady-state ticks skip scanning SQLite.
        assert!(
            drain_removed_replies(
                "desktop",
                proved,
                &mut client,
                &control,
                &local,
                &mut clean_gen,
            )
            .is_ok()
        );
        assert_eq!(
            local
                .lock()
                .unwrap()
                .pending_device_removal_replies("desktop")
                .unwrap()
                .len(),
            1
        );
        // Waking for the new removal reply bumps the generation and drains it.
        control.wake_for_removed_reply();
        assert!(
            drain_removed_replies(
                "desktop",
                proved,
                &mut client,
                &control,
                &local,
                &mut clean_gen,
            )
            .is_ok()
        );
        assert_eq!(clean_gen, control.removed_replies_gen());
        assert!(
            local
                .lock()
                .unwrap()
                .pending_device_removal_replies("desktop")
                .unwrap()
                .is_empty()
        );
    }
}
