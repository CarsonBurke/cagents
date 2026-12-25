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
//! device, its link changes, or this computer wakes from sleep.

use super::{AcceptanceError, Delivery, Message, Party, Sent, State};
use crate::{
    agent_execution::{
        Lineage,
        mailbox::{MAX_MESSAGE_BYTES, MAX_PENDING, MAX_WAIT_MS, NO_SESSION},
    },
    control::{ControlClient, ControlError, Hangup},
    device_trust::{
        DeviceRelayStatus, LinkId, RELAY_WATCH, Relay, RelayReply, RelayState, RelayedMail,
        SECRET_BYTES, peer_lineage,
    },
    host::{SharedHost, agent_execution::SharedRegistry, device_trust as trust, state::HostLock},
    model::{MessageId, TerminalId},
    process::clock::SleepWatch,
    terminal_ipc::{ProtocolError, ProtocolErrorCode},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Condvar, Mutex, MutexGuard, Weak},
    thread::JoinHandle,
    time::{Duration, Instant},
};

/// How long one exchange other than a watch may take.
const REQUEST: Duration = Duration::from_secs(20);
/// The first pause before making a failed connection again, doubled after
/// each failure in a row up to [`LAST_RETRY`].
const FIRST_RETRY: Duration = Duration::from_secs(2);
const LAST_RETRY: Duration = Duration::from_secs(5 * 60);
/// The pause before asking again a device whose daemon predates the relay;
/// a session reaching the device, as after it is updated, asks at once.
const UNSUPPORTED_RETRY: Duration = Duration::from_secs(60 * 60);
/// How much sleep of this computer ends a pause, since what was out of reach
/// before may no longer be.
const SLEPT: Duration = Duration::from_secs(20);
/// How often a pause looks for that. The clock it waits by stops with the
/// computer, so it would otherwise sit out the rest of its time after a wake.
const WAKE_CHECK: Duration = if cfg!(test) {
    Duration::from_millis(5)
} else {
    Duration::from_secs(10)
};
/// The most of a relayed sender's title kept.
const TITLE_CHARS: usize = 256;
/// The most of a relay failure reason kept for status reporting.
const REASON_CHARS: usize = 256;

/// Strips ANSI escapes and control characters from a relay failure reason,
/// collapses runs of whitespace to single spaces, and caps length so an
/// untrusted peer or multiline SSH banner cannot bloat IPC status frames.
fn sanitize_reason(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(REASON_CHARS));
    let mut chars = raw.chars().peekable();
    let mut count = 0usize;
    let mut pending_space = false;
    let mut truncated = false;

    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    for next in chars.by_ref() {
                        if ('@'..='~').contains(&next) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    while let Some(next) = chars.next() {
                        if next == '\x07' {
                            break;
                        }
                        if next == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                _ => {}
            }
            continue;
        }
        if ch.is_control() || ch.is_whitespace() {
            if !out.is_empty() {
                pending_space = true;
            }
            continue;
        }
        if pending_space {
            if count + 1 >= REASON_CHARS {
                truncated = true;
                break;
            }
            out.push(' ');
            count += 1;
            pending_space = false;
        }
        if count >= REASON_CHARS {
            truncated = true;
            break;
        }
        out.push(ch);
        count += 1;
    }
    if truncated {
        while out.ends_with(' ') {
            out.pop();
        }
        out.push('…');
    }
    out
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
#[derive(Default)]
struct Control {
    state: Mutex<ControlState>,
    changed: Condvar,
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
}

impl Default for ControlState {
    fn default() -> Self {
        Self {
            stopped: false,
            kicked: false,
            hangup: None,
            full: BTreeSet::new(),
            relay_state: RelayState::Connecting,
        }
    }
}

/// How a pause ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Paused {
    /// It ran out, or something asked for the connection at once.
    Over,
    /// This computer slept, during it or during the attempt before it.
    Woke,
    Stopped,
}

impl Control {
    fn state(&self) -> MutexGuard<'_, ControlState> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn stop(&self) {
        let mut state = self.state();
        state.stopped = true;
        state.full.clear();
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

    fn set_relay_state(&self, relay_state: RelayState) {
        self.state().relay_state = relay_state;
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
    fn retry(&self) {
        let mut state = self.state();
        if state.hangup.is_none() {
            state.kicked = true;
            state.relay_state = RelayState::Connecting;
            self.changed.notify_all();
        }
    }

    fn stopped(&self) -> bool {
        self.state().stopped
    }

    /// Records `next_state` unless stopped or already kicked, then waits
    /// `pause`, or until kicked, stopped, or `slept` says this computer did.
    fn pause_in_state(
        &self,
        pause: Duration,
        next_state: RelayState,
        slept: &mut dyn FnMut() -> bool,
    ) -> Paused {
        let until = Instant::now() + pause;
        let mut state = self.state();
        if !state.stopped && !state.kicked {
            state.relay_state = next_state;
        }
        loop {
            if state.stopped {
                return Paused::Stopped;
            }
            if std::mem::take(&mut state.kicked) {
                return Paused::Over;
            }
            if slept() {
                return Paused::Woke;
            }
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Paused::Over;
            }
            state = self
                .changed
                .wait_timeout_while(state, left.min(WAKE_CHECK), |state| {
                    !state.stopped && !state.kicked
                })
                .unwrap_or_else(|p| p.into_inner())
                .0;
        }
    }

    /// Pauses after `failure`, which followed `failures` others in a row and
    /// is said as `reason`. Returns `false` once stopped.
    fn pause_after(
        &self,
        failure: &Failure,
        reason: String,
        failures: &mut u32,
        slept: &mut dyn FnMut() -> bool,
    ) -> bool {
        let (pause, next_state) = match failure {
            Failure::Unsupported => (UNSUPPORTED_RETRY, RelayState::NeedsUpdate),
            Failure::Failed(_) | Failure::Refused(_) => (
                FIRST_RETRY
                    .saturating_mul(1 << (*failures).min(8))
                    .min(LAST_RETRY),
                RelayState::BackingOff { reason },
            ),
        };
        *failures = failures.saturating_add(1);
        // Natural retry wakeups keep `BackingOff` / `NeedsUpdate` until `prove`
        // succeeds, preserving error context and avoiding hourly flicker.
        match self.pause_in_state(pause, next_state, slept) {
            Paused::Over => true,
            // The network can take a while to return after a wake, so the
            // pauses start short again too.
            Paused::Woke => {
                *failures = 0;
                true
            }
            Paused::Stopped => false,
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

/// Why a connection to a device ended.
enum Failure {
    /// The device's daemon predates the relay.
    Unsupported,
    /// The device answered with a refusal.
    Refused(ControlError),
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
            Self::Failed(error) => f.write_str(error),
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
struct Proved {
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
    let socket = crate::device::registry()
        .connect_saved(device)?
        .existing_socket_path()?;
    prove(
        ControlClient::connect_with_hangup_before(&socket, deadline, connected)?,
        device,
        link,
        deadline,
    )
}

/// What became of a request to a device: a refusal, which asking again
/// would not change, or a failure to hear back.
fn answered(error: ControlError) -> Failure {
    match error {
        error @ ControlError::Remote { .. } => Failure::Refused(error),
        error => error.into(),
    }
}

/// `client`, a connection to `device`, proved as this computer's relay by
/// `deadline`, by `link` alone. A link this computer no longer allows, or one
/// the device does not know, is refused.
fn prove(
    mut client: ControlClient,
    device: &str,
    link: LinkId,
    deadline: Instant,
) -> Result<(ControlClient, Proved), Failure> {
    let mut proved = None;
    let sign = |nonce: &[u8; SECRET_BYTES]| {
        let trust::SignedRelay { link, peer, proof } =
            trust::sign_relay(device, link, nonce).map_err(refusal)?;
        proved = Some(Proved { link, peer });
        Ok((peer, proof))
    };
    if !client.prove_relay(sign, deadline).map_err(answered)? {
        return Err(Failure::Unsupported);
    }
    let proved = proved.ok_or_else(|| Failure::Failed("the relay was not signed".into()))?;
    Ok((client, proved))
}

/// Relays `device`'s mail by `link` until stopped.
fn watch(
    device: &str,
    link: LinkId,
    control: &Control,
    host: &Weak<HostLock>,
    registry: &SharedRegistry,
) {
    let mut failures = 0u32;
    let mut said = None::<String>;
    let mut asleep = SleepWatch::new(SLEPT);
    loop {
        let connected = connect(device, link, Instant::now() + REQUEST, |hangup| {
            let mut state = control.state();
            if state.stopped {
                return Err(std::io::Error::other("the relay stopped"));
            }
            // Connecting answers any kick from before; one from now on ends
            // this connection to make it again.
            state.kicked = false;
            state.hangup = Some(hangup);
            Ok(())
        });
        let ended = connected.and_then(|(mut client, proved)| {
            control.set_relay_state(RelayState::Connected);
            if said.take().is_some() {
                tracing::info!(%device, "relaying mail from the device again");
            }
            let mut refused = BTreeSet::new();
            while !control.stopped() {
                carry(
                    device,
                    proved,
                    &mut client,
                    &mut refused,
                    control,
                    host,
                    registry,
                )?;
                // Only a device that answers is in reach again: one that
                // refuses each watch is asked ever less often.
                failures = 0;
            }
            Ok(())
        });
        let kicked = {
            let mut state = control.state();
            state.hangup = None;
            state.full.clear();
            std::mem::take(&mut state.kicked)
        };
        let failure = match ended {
            Err(failure) if !control.stopped() => failure,
            _ => return,
        };
        // Ended to be made again at once, which is no failure.
        if kicked {
            control.set_relay_state(RelayState::Connecting);
            continue;
        }
        let reason = sanitize_reason(&failure.to_string());
        if said.as_ref() != Some(&reason) {
            tracing::warn!(%device, error = %reason, "cannot relay mail from the device");
            said = Some(reason.clone());
        }
        if !control.pause_after(&failure, reason, &mut failures, &mut || {
            asleep.slept().is_some()
        }) {
            return;
        }
    }
}

/// Waits for the mail `device` gives over `client`, keeps it here, and only
/// then tells the device it was kept. `proved` is what `client` was proved
/// by, and `refused` the sessions here that take no mail now.
fn carry(
    device: &str,
    proved: Proved,
    client: &mut ControlClient,
    refused: &mut BTreeSet<Lineage>,
    control: &Control,
    host: &Weak<HostLock>,
    registry: &SharedRegistry,
) -> Result<(), Failure> {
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
    let watch = Relay::Watch {
        refused: refused.iter().copied().collect(),
    };
    // Longer than the device holds a watch, so only a lost connection runs
    // out of time.
    let mail = client.relay(watch, Instant::now() + RELAY_WATCH + REQUEST);
    // Clear `full` as soon as `Watch` returns so local delivery cannot hang up
    // the socket mid-`Acknowledge`; the next `carry` re-populates `full` under
    // `registry` before blocking in `Watch` again.
    control.set_full(BTreeSet::new());
    let mail = match mail? {
        Some(RelayReply::Mail(mail)) => mail,
        Some(_) => return Err(Failure::Failed("the device answered out of turn".into())),
        None => return Err(Failure::Unsupported),
    };
    // The link may have been replaced or taken from the agents here while
    // the answer was on its way.
    if trust::allowed_links().map_err(Failure::Failed)?.get(device) != Some(&proved.link) {
        return Err(Failure::Failed("its link changed".into()));
    }
    if mail.is_empty() {
        return Ok(());
    }
    let now = super::super::now();
    let mut taken: BTreeMap<Lineage, Vec<MessageId>> = BTreeMap::new();
    let mut kept = false;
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
                tracing::warn!(%device, %lineage, "the device relayed mail for a session here that never used it; it stays there");
                refused.insert(lineage);
                continue;
            }
            let Some(mut message) = message(mail, proved.peer, device, now) else {
                // The device keeps only what a message may be, so this is a
                // device out of step with this computer; it is let go rather
                // than given again forever.
                tracing::warn!(%device, %id, "the device relayed a message this computer cannot keep");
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
                Ok(()) => {
                    kept = true;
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
        match client.relay(
            Relay::Acknowledge { lineage, ids },
            Instant::now() + REQUEST,
        )? {
            Some(RelayReply::Acknowledged) => {}
            _ => return Err(Failure::Failed("the device answered out of turn".into())),
        }
    }
    Ok(())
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

/// Records that this computer's session of `lineage` proved itself to
/// `device`, which keeps the mail it gets there for it, and makes the
/// connection to the device again at once if it is down.
pub(in crate::host) fn reached(host: &SharedHost, device: &str, lineage: Lineage) {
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
        Ok(false) => {}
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
        device_trust::{LinkKey, Request},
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
        let mut refused = BTreeSet::new();
        let control = Control::default();
        assert!(
            carry(
                "desktop",
                proved,
                &mut client,
                &mut refused,
                &control,
                &host,
                &local,
            )
            .is_ok()
        );
        assert_eq!(refused, BTreeSet::from([stranger]));
        assert!(control.state().full.is_empty());
        let kept = local.lock().unwrap().deliverable_to(here, now()).unwrap();
        assert_eq!(
            kept.iter().map(|message| message.id).collect::<Vec<_>>(),
            [answer.id, question.id]
        );
        let kept_answer = &kept[0];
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
                &control,
                &host,
                &local,
            )
            .is_ok()
        );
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
                &mut || false,
            ),
            Paused::Over
        );
        assert_eq!(c_backoff.state().relay_state, RelayState::Connecting);

        drop(tx);
        relays.stop();
    }

    /// A device out of reach for hours is tried again as soon as this
    /// computer wakes, and soon again if the network isn't back by then.
    #[test]
    fn waking_ends_a_long_pause_and_starts_the_short_ones_again() {
        let control = Control::default();
        let failure = Failure::Failed("no route to host".into());
        let mut failures = 12;
        let mut looks = 0;
        let paused = Instant::now();
        assert!(control.pause_after(
            &failure,
            "no route to host".into(),
            &mut failures,
            &mut || {
                looks += 1;
                looks == 3
            }
        ));
        assert!(paused.elapsed() < FIRST_RETRY);
        assert_eq!(looks, 3, "it kept waiting while the computer was awake");
        assert_eq!(failures, 0);
        // It has yet to reach the device, and still says why.
        assert_eq!(
            control.state().relay_state,
            RelayState::BackingOff {
                reason: "no route to host".into(),
            }
        );

        // Being asked for ends a pause too, but says nothing of the network.
        control.kick();
        let mut failures = 12;
        assert!(control.pause_after(&failure, String::new(), &mut failures, &mut || false));
        assert_eq!(failures, 13);

        // A stop wins over a wake.
        control.stop();
        assert!(!control.pause_after(&failure, String::new(), &mut failures, &mut || true));
    }

    #[test]
    fn a_pause_runs_its_time_while_the_computer_stays_awake() {
        let control = Control::default();
        let begun = Instant::now();
        assert_eq!(
            control.pause_in_state(WAKE_CHECK * 3, RelayState::NeedsUpdate, &mut || false),
            Paused::Over
        );
        assert!(begun.elapsed() >= WAKE_CHECK * 3);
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
}
