use std::{
    collections::{BTreeMap, VecDeque},
    io,
    net::Shutdown,
    os::unix::{net::UnixStream, process::CommandExt},
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    sync::{
        Arc, Condvar, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use arc_swap::{ArcSwap, ArcSwapOption};
use crossbeam_channel::{Receiver, Sender, TryRecvError, TrySendError};
use thiserror::Error;

use crate::{
    control::{ControlClient, ControlError, DaemonConnect, DaemonHandshake},
    model::{HostSessionProof, TerminalId, TerminalSession},
    upgrade::handoff::{STARTUP_BASE, StartupInventory},
};

#[cfg(any(
    target_os = "macos",
    all(test, not(any(feature = "host", feature = "ui")))
))]
use super::ipc::client_session::connect_until_with_owner;

use super::{
    KeyInput, MouseInput, PasteOrigin, RenderSnapshot, TerminalEvent, TerminalSendError,
    TerminalSize, TerminalWake,
    ipc::{
        ClientEnvelope, ClientRequest, FrameCodec, FrameError, MAX_FRAME_BYTES, MAX_INPUT_BYTES,
        PROTOCOL_VERSION, ProtocolError, ProtocolErrorCode, ResumeCursor, SUPPRESS_GRID_REPLAY,
        ServerEnvelope, ServerMessage, ServerResponse, TerminalScroll, TerminalSnapshot,
        TerminalSpawnOptions, TerminalVisibility, WireTerminalSize,
        client_session::{
            DeadlineReader, DeadlineWriter, HandshakeError, ReplyError, connect_until,
            validate_handshake,
        },
        daemon_socket_path, write_frame,
    },
};

// A last-frame placeholder only covers rapid navigation and the reveal
// round trip. Cold terminals must release it even when no new output arrives.
const RETAINED_FRAME_TTL: Duration = Duration::from_secs(5);
const COMMAND_CAPACITY: usize = 256;
const EVENT_CAPACITY: usize = 256;
const MAX_IN_FLIGHT_REQUESTS: usize = 64;
// Used only while authenticating, before the terminal is attached or accepts
// input. Connected clients are wake-driven by `wait_for_client_work`.
const HANDSHAKE_POLL_INTERVAL: Duration = Duration::from_millis(100);
const INITIAL_RECONNECT_DELAY: Duration = Duration::from_millis(50);
const MAX_RECONNECT_DELAY: Duration = Duration::from_secs(1);
const DAEMON_READY_TIMEOUT: Duration = Duration::from_secs(5);
const DAEMON_READY_POLL_INTERVAL: Duration = Duration::from_millis(25);

type WakeCallback = dyn Fn(TerminalWake) + Send + Sync + 'static;

struct WorkerStop {
    requested: AtomicBool,
    worker: OnceLock<thread::Thread>,
    notification_tx: Sender<()>,
    notification_rx: Receiver<()>,
    connection: Mutex<Option<UnixStream>>,
}

impl Default for WorkerStop {
    fn default() -> Self {
        let (notification_tx, notification_rx) = crossbeam_channel::bounded(1);
        Self {
            requested: AtomicBool::new(false),
            worker: OnceLock::new(),
            notification_tx,
            notification_rx,
            connection: Mutex::new(None),
        }
    }
}

impl WorkerStop {
    fn register_current_thread(&self) {
        let _ = self.worker.set(thread::current());
    }

    fn request(&self) {
        self.requested.store(true, Ordering::Release);
        if let Ok(connection) = self.connection.lock()
            && let Some(connection) = connection.as_ref()
        {
            let _ = connection.shutdown(std::net::Shutdown::Both);
        }
        let _ = self.notification_tx.try_send(());
        if let Some(worker) = self.worker.get() {
            worker.unpark();
        }
    }

    fn is_requested(&self) -> bool {
        self.requested.load(Ordering::Acquire)
    }

    fn register_connection(
        &self,
        stream: &UnixStream,
    ) -> std::io::Result<ConnectionRegistration<'_>> {
        let mut connection = self
            .connection
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        *connection = Some(stream.try_clone()?);
        if self.is_requested() {
            stream.shutdown(std::net::Shutdown::Both)?;
        }
        Ok(ConnectionRegistration(self))
    }

    fn notification(&self) -> &Receiver<()> {
        &self.notification_rx
    }

    fn wait_timeout(&self, timeout: Duration) -> bool {
        if !self.is_requested() {
            thread::park_timeout(timeout);
        }
        self.is_requested()
    }
}

struct ConnectionRegistration<'a>(&'a WorkerStop);
impl Drop for ConnectionRegistration<'_> {
    fn drop(&mut self) {
        self.0
            .connection
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
    }
}

#[derive(Debug, Error)]
pub enum HostedTerminalStartError {
    #[error("the expected cagents daemon proof is incomplete")]
    InvalidProof,
    #[error("could not locate the cagents daemon socket: {0}")]
    SocketPath(#[source] io::Error),
    #[error("could not start the hosted terminal client: {0}")]
    Worker(#[source] io::Error),
    #[error("could not locate the running application binary: {0}")]
    CurrentExecutable(#[source] io::Error),
    #[error("the sibling cagentsd binary does not exist at {0}")]
    HostBinaryMissing(PathBuf),
    #[error(transparent)]
    EditorInstallation(io::Error),
    #[error("could not launch cagentsd at {path}: {source}")]
    LaunchHost {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("cagents daemon did not become ready at {path} within {timeout:?}")]
    HostReadyTimeout { path: PathBuf, timeout: Duration },
    #[error("could not complete cagents daemon startup: {0}")]
    HostStartup(String),
    #[error("cagents is updating; try again shortly")]
    UpdateInProgress(#[source] crate::instance::UpdateInProgress),
    #[error("could not verify the running cagents daemon: {0}")]
    HostProtocol(#[source] crate::control::ControlError),
    #[error(
        "the running daemon uses protocol {actual}; this executable expects {PROTOCOL_VERSION}. Rebuild the matched executables; for a development session, run scripts/run-development --fresh-daemon (this stops its jobs and background subagents)"
    )]
    HostIncompatible { actual: u16 },
    #[error("cagents daemon exited before becoming ready at {path}: {status}")]
    HostExited { path: PathBuf, status: ExitStatus },
    /// A daemon in another runtime directory serves this instance's data.
    #[error("{0}")]
    StateServedElsewhere(crate::instance::state_claim::StateInUse),
    #[error("could not connect to the cagents daemon socket at {path}: {source}")]
    HostSocket {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    /// Connecting to a daemon whose readiness this process does not prove,
    /// such as a remote device's, failed. Its own words are the caller's.
    #[error(transparent)]
    Connect(crate::control::ControlError),
}

/// A daemon proven ready by the handshake of the connection it hands over.
#[derive(Debug)]
pub struct ReadyDaemon {
    pub socket: PathBuf,
    pub client: crate::control::ControlClient,
}

#[derive(Default)]
struct AttachmentState {
    confirmed: bool,
    /// The exact terminal was accepted on the current observed connection.
    /// Unlike remembered identity, this is retired when that connection ends.
    current_proof: Option<HostSessionProof>,
    failure: Option<String>,
}

struct CurrentAttachment<'a>(&'a HostedPublishedState);

impl Drop for CurrentAttachment<'_> {
    fn drop(&mut self) {
        self.0.clear_current_attachment();
    }
}

#[derive(Default)]
struct OutputObservation {
    epoch: u64,
    pending: bool,
}

struct RetainedFrame {
    snapshot: Arc<RenderSnapshot>,
    expires: Instant,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum InputRejectionReason {
    QueueFull,
    WorkerClosed,
    Coalesced,
}

impl InputRejectionReason {
    fn message(self) -> &'static str {
        match self {
            Self::QueueFull => {
                "The terminal input queue is full; input was not accepted. Retry when output drains."
            }
            Self::WorkerClosed => "The terminal is not accepting input; this input was not sent.",
            Self::Coalesced => "Terminal input was refused before it was sent.",
        }
    }
}

struct HostedPublishedState {
    execution_instance: Mutex<Option<uuid::Uuid>>,
    snapshot: ArcSwap<RenderSnapshot>,
    /// The last grid a hibernated view showed.
    ///
    /// Hibernating gives the grid up as a delta base: the daemon releases the
    /// view's visuals, so `snapshot` becomes a detached marker and the next
    /// frame is asked for whole. The picture itself is kept here, so a pane
    /// that comes back shows what it last showed until that frame lands
    /// rather than an empty rectangle. The worker releases it after a short
    /// grace, or immediately when a live frame replaces it.
    retained: ArcSwapOption<RetainedFrame>,
    generation: AtomicU64,
    event_sequence: AtomicU64,
    activity: Mutex<Option<crate::model::TerminalOutputActivity>>,
    agent_activity: Mutex<Option<crate::agent::Activity>>,
    activity_current: AtomicBool,
    acknowledged_generation: AtomicU64,
    acknowledgement_tx: Sender<()>,
    acknowledgement_rx: Receiver<()>,
    /// The newest generation, or repaint reason, a wake has already announced
    /// to the UI.
    ///
    /// A published generation is announced exactly once, which is what keeps a
    /// terminal at full output rate to one wake per drawn frame: the daemon
    /// withholds the next capture until the UI acknowledges this generation,
    /// so generations arrive no faster than frames are drawn. Coalescing on a
    /// bare "a wake is pending" flag did the same arithmetic but could only be
    /// cleared by a draw, so a wake that no draw ever answered suppressed
    /// every later generation - the terminal then stayed frozen until an
    /// unrelated pointer event repainted the widget from this snapshot.
    announced_generation: AtomicU64,
    semantic_wake_pending: AtomicBool,
    // At most one coalesced local refusal outlives a full semantic inbox. No
    // input bytes, daemon error payload or unbounded per-request list is kept.
    input_rejection: Mutex<Option<(Sender<TerminalEvent>, &'static str, InputRejectionReason)>>,
    output_observation: Mutex<OutputObservation>,
    visibility: AtomicU8,
    proof: Mutex<Option<HostSessionProof>>,
    attachment: Mutex<AttachmentState>,
    attachment_changed: Condvar,
    wake: Arc<WakeCallback>,
}

impl HostedPublishedState {
    fn observe_worker(&self, instance: uuid::Uuid) -> bool {
        let mut current = self
            .execution_instance
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if instance.is_nil() || current.is_some_and(|current| current != instance) {
            return false;
        }
        *current = Some(instance);
        self.request_semantic_wake();
        true
    }

    fn new(
        expected_host: Option<HostSessionProof>,
        visible: bool,
        wake: Arc<WakeCallback>,
    ) -> Self {
        let (acknowledgement_tx, acknowledgement_rx) = crossbeam_channel::bounded(1);
        Self {
            execution_instance: Mutex::new(None),
            snapshot: ArcSwap::from_pointee(RenderSnapshot::empty()),
            retained: ArcSwapOption::empty(),
            generation: AtomicU64::new(0),
            event_sequence: AtomicU64::new(0),
            activity: Mutex::new(None),
            agent_activity: Mutex::new(None),
            activity_current: AtomicBool::new(false),
            acknowledged_generation: AtomicU64::new(0),
            acknowledgement_tx,
            acknowledgement_rx,
            announced_generation: AtomicU64::new(0),
            semantic_wake_pending: AtomicBool::new(false),
            input_rejection: Mutex::new(None),
            output_observation: Mutex::new(OutputObservation::default()),
            visibility: AtomicU8::new(Self::visibility_code(if visible {
                TerminalVisibility::Visible
            } else {
                TerminalVisibility::Hidden
            })),
            proof: Mutex::new(expected_host),
            attachment: Mutex::new(AttachmentState::default()),
            attachment_changed: Condvar::new(),
            wake,
        }
    }

    fn publish(&self, snapshot: RenderSnapshot) {
        let generation = snapshot.generation;
        let current_generation = self.generation.load(Ordering::Acquire);
        if generation < current_generation
            || generation == current_generation && !self.snapshot.load().detached
        {
            return;
        }
        let activity = snapshot.activity;
        let live = !snapshot.detached;
        self.snapshot.store(Arc::new(snapshot));
        if live {
            self.retained.store(None);
        }
        self.generation.store(generation, Ordering::Release);
        self.observe_activity(activity);
        if generation == current_generation {
            // Past the guard above, a repeat of the current generation is a
            // hibernated view being repopulated. The grid's own number cannot
            // express that, so only a repaint announcement carries it.
            self.announce_repaint(generation);
        } else {
            self.request_wake(generation);
        }
    }

    fn activity(&self) -> Option<crate::model::TerminalOutputActivity> {
        if !self.activity_current.load(Ordering::Acquire) {
            return None;
        }
        *self
            .activity
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    fn observe_activity(&self, observed: Option<crate::model::TerminalOutputActivity>) {
        let Some(observed) = observed else {
            self.invalidate_activity();
            return;
        };
        let mut activity = self
            .activity
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if activity.is_some_and(|old| {
            observed.sequence < old.sequence || observed.sequence == old.sequence && observed != old
        }) {
            return;
        }
        let changed = *activity != Some(observed) || !self.activity_current.load(Ordering::Acquire);
        *activity = Some(observed);
        self.activity_current.store(true, Ordering::Release);
        drop(activity);
        if changed {
            // An activity fact changes what the card chrome reads without
            // advancing the grid, so the generation cannot carry it.
            self.announce_repaint(self.generation.load(Ordering::Acquire));
        }
    }

    fn invalidate_activity(&self) {
        if self.activity_current.swap(false, Ordering::AcqRel) {
            self.announce_repaint(self.generation.load(Ordering::Acquire));
        }
    }

    fn observe_agent_activity(
        &self,
        events: &Sender<TerminalEvent>,
        observed: Option<crate::agent::Activity>,
    ) -> Result<(), TrySendError<TerminalEvent>> {
        let mut current = self
            .agent_activity
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if *current == observed {
            return Ok(());
        }
        let sent = events.try_send(TerminalEvent::AgentActivityChanged(observed));
        *current = observed;
        drop(current);
        self.request_semantic_wake();
        sent
    }

    /// Resolves an incoming repaint against the snapshot this client already
    /// holds, publishing the result.
    ///
    /// Returns `false` when the daemon's delta base is no longer what this
    /// client holds — the local snapshot was replaced by a detached marker on
    /// hibernate, or the grid was resized between frames. The caller must then
    /// ask for a full repaint; silently keeping the stale grid would render
    /// stale text indefinitely.
    fn apply(&self, snapshot: TerminalSnapshot) -> bool {
        // A reply can already be in flight when its view disappears. Do not
        // resolve row deltas or repopulate hibernated visuals in the background;
        // reveal requests the latest grid against the snapshot we actually kept.
        if !self.is_visible() {
            return true;
        }
        let apply_started =
            tracing::enabled!(target: "cagents::terminal_pipeline", tracing::Level::TRACE)
                .then(std::time::Instant::now);
        let current = self.snapshot.load();
        match snapshot.apply(Some(current.as_ref())) {
            Ok(resolved) => {
                self.publish(resolved);
                if let Some(started) = apply_started {
                    tracing::trace!(target: "cagents::terminal_pipeline", stage = "snapshot_apply",
                        generation = self.generation.load(Ordering::Acquire),
                        elapsed_ns = started.elapsed().as_nanos() as u64);
                }
                true
            }
            Err(error) => {
                tracing::debug!(
                    ?error,
                    "could not apply an incremental terminal snapshot; requesting a full repaint"
                );
                false
            }
        }
    }

    fn mark_detached(&self) {
        let generation = self.generation.load(Ordering::Acquire);
        self.snapshot
            .store(Arc::new(RenderSnapshot::detached(generation)));
        // The terminal could not be attached, so there is no next frame for
        // an old picture to stand in for.
        self.retained.store(None);
        // The marker replaces the grid under the generation it already had,
        // so only a repaint announcement can carry it to the UI.
        self.announce_repaint(generation);
    }

    /// Announces a newly published generation, at most once.
    ///
    /// The watermark is the whole of the coalescing: the daemon withholds the
    /// next capture until the UI acknowledges this generation, so announcing
    /// each generation once is one wake per drawn frame. Crucially it does not
    /// depend on a draw ever happening - a generation the UI never drew cannot
    /// silence the generation after it.
    fn request_wake(&self, generation: u64) {
        if !self.is_visible() {
            return;
        }
        if self
            .announced_generation
            .fetch_max(generation, Ordering::AcqRel)
            < generation
        {
            (self.wake)(TerminalWake { generation });
        }
    }

    /// Announces a repaint the grid's generation cannot express: a reveal, a
    /// detached marker, or an activity fact that changed under the generation
    /// already announced.
    ///
    /// These are transitions rather than output, so they are announced
    /// unconditionally. A transition that coincides with a publication still
    /// costs one wake, because the watermark it advances is what makes that
    /// publication's own announcement a no-op.
    fn announce_repaint(&self, generation: u64) {
        if !self.is_visible() {
            return;
        }
        self.announced_generation
            .fetch_max(generation, Ordering::AcqRel);
        (self.wake)(TerminalWake { generation });
    }

    fn request_semantic_wake(&self) {
        if self
            .semantic_wake_pending
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            (self.wake)(TerminalWake {
                generation: self.generation.load(Ordering::Acquire),
            });
        }
    }

    fn observe_output(&self, epoch: u64) {
        let mut observation = self
            .output_observation
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if epoch != observation.epoch || observation.pending {
            return;
        }
        observation.pending = true;
        drop(observation);
        self.request_semantic_wake();
    }

    fn take_observed_output(&self) -> bool {
        let mut observation = self
            .output_observation
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        std::mem::take(&mut observation.pending)
    }

    fn begin_event_drain(&self) {
        self.semantic_wake_pending.store(false, Ordering::Release);
        let mut pending = self
            .input_rejection
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let full = if let Some((events, operation, reason)) = pending.take() {
            match events.try_send(Self::input_rejected(operation, reason)) {
                Ok(()) | Err(TrySendError::Disconnected(_)) => false,
                Err(TrySendError::Full(_)) => {
                    *pending = Some((events, operation, reason));
                    true
                }
            }
        } else {
            false
        };
        drop(pending);
        if full {
            // This drain frees inbox capacity. A second semantic turn must
            // retry the retained notice even if no further server data arrives.
            self.request_semantic_wake();
        }
    }

    fn input_rejected(operation: &'static str, reason: InputRejectionReason) -> TerminalEvent {
        TerminalEvent::InputRejected {
            operation,
            message: reason.message().into(),
        }
    }

    fn reject_input(
        &self,
        events: &Sender<TerminalEvent>,
        operation: &'static str,
        reason: InputRejectionReason,
    ) {
        let mut pending = self
            .input_rejection
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let (operation, reason) = if let Some((_, _, previous)) = pending.as_ref() {
            (
                "send terminal input",
                if *previous == reason {
                    reason
                } else {
                    InputRejectionReason::Coalesced
                },
            )
        } else {
            (operation, reason)
        };
        match events.try_send(Self::input_rejected(operation, reason)) {
            Ok(()) | Err(TrySendError::Disconnected(_)) => *pending = None,
            Err(TrySendError::Full(_)) => *pending = Some((events.clone(), operation, reason)),
        }
        drop(pending);
        // Never wait on the UI here: Stop and queued ShutdownTerminal must
        // remain serviceable while its bounded event channel is full.
        self.request_semantic_wake();
    }

    fn hibernate(&self) {
        self.hibernate_at(Instant::now());
    }

    fn hibernate_at(&self, now: Instant) {
        self.set_visibility(TerminalVisibility::Hibernated);
        let generation = self.generation.load(Ordering::Acquire);
        // Kept before the marker replaces it, so no draw falls between the
        // two and finds neither. A view hibernated again before its next
        // frame arrived keeps the picture it already had.
        let last = self.snapshot.load_full();
        if !last.detached && last.rows > 0 {
            self.retained.store(Some(Arc::new(RetainedFrame {
                snapshot: Arc::clone(&last),
                expires: now + RETAINED_FRAME_TTL,
            })));
            // A failed attach replaces the grid and then drops the picture.
            // If it did the first before the store above, it did the second
            // before it too, and the picture must not outlive it.
            if !Arc::ptr_eq(&last, &self.snapshot.load_full()) {
                self.retained.store(None);
            }
        }
        self.snapshot
            .store(Arc::new(RenderSnapshot::detached(generation)));
        // This channel is a data-free worker wake. The acknowledgement
        // watermark is unchanged, so this does not return extra redraw credit.
        // Wake after publication even if Hibernate was already drained before
        // the UI stored the placeholder and its expiration deadline.
        let _ = self.acknowledgement_tx.try_send(());
    }

    fn expire_retained(&self, now: Instant) {
        if self
            .retained
            .load()
            .as_ref()
            .is_none_or(|frame| frame.expires > now)
        {
            return;
        }
        self.retained.rcu(|retained| {
            retained
                .as_ref()
                .filter(|frame| frame.expires > now)
                .cloned()
        });
    }

    fn retained_expiration(&self) -> Receiver<Instant> {
        match self.retained.load().as_ref() {
            Some(frame) => {
                crossbeam_channel::after(frame.expires.saturating_duration_since(Instant::now()))
            }
            None => crossbeam_channel::never(),
        }
    }

    /// What the view draws: the live grid, or the last one this terminal
    /// showed while a hibernated view waits for its next.
    fn frame(&self) -> Arc<RenderSnapshot> {
        let snapshot = self.snapshot.load_full();
        if snapshot.detached
            && let Some(retained) = self.retained.load_full()
            && retained.expires > Instant::now()
        {
            return Arc::clone(&retained.snapshot);
        }
        snapshot
    }

    fn snapshot_cursor(&self) -> u64 {
        // Reconnect/attach replay has no visibility vote yet. A hidden view
        // needs semantic history, not a grid; reveal will request a real cursor.
        if !self.is_visible() {
            return SUPPRESS_GRID_REPLAY;
        }
        let snapshot = self.snapshot.load();
        if snapshot.detached {
            0
        } else {
            snapshot.generation
        }
    }

    fn needs_snapshot(&self, generation: u64, snapshot_pending: bool) -> bool {
        self.is_visible() && generation > self.snapshot_cursor() && !snapshot_pending
    }

    /// Records that the UI drew `observed_generation`, returning the redraw
    /// credit the daemon withholds its next capture for.
    ///
    /// It deliberately re-arms nothing. Every published generation announces
    /// itself exactly once, so there is no announcement for a draw to release -
    /// and no window between clearing a flag and re-reading the published
    /// generation for a publication to fall into.
    fn acknowledge(&self, observed_generation: u64) {
        let previous = self
            .acknowledged_generation
            .fetch_max(observed_generation, Ordering::AcqRel);
        if observed_generation > previous {
            // Returning redraw credit must wake the socket worker even when
            // the daemon is waiting for that credit and no input is arriving.
            // The atomic carries the newest generation; one queued edge is
            // sufficient regardless of how many frames the UI acknowledges.
            let _ = self.acknowledgement_tx.try_send(());
        }
    }

    fn set_visible(&self, visible: bool) {
        self.set_visibility(if visible {
            TerminalVisibility::Visible
        } else {
            TerminalVisibility::Hidden
        });
    }

    fn set_visibility(&self, visibility: TerminalVisibility) {
        self.visibility
            .store(Self::visibility_code(visibility), Ordering::Release);
        if visibility == TerminalVisibility::Visible {
            // A revealed view holds a detached marker or a grid the UI has
            // already drawn, so no generation is owed to it; the repaint is.
            self.announce_repaint(self.generation.load(Ordering::Acquire));
        }
    }

    fn is_visible(&self) -> bool {
        self.desired_visibility() == TerminalVisibility::Visible
    }

    fn desired_visibility(&self) -> TerminalVisibility {
        match self.visibility.load(Ordering::Acquire) {
            0 => TerminalVisibility::Visible,
            1 => TerminalVisibility::Hidden,
            2 => TerminalVisibility::Hibernated,
            _ => unreachable!("hosted terminal visibility encoding is invalid"),
        }
    }

    const fn visibility_code(visibility: TerminalVisibility) -> u8 {
        match visibility {
            TerminalVisibility::Visible => 0,
            TerminalVisibility::Hidden => 1,
            TerminalVisibility::Hibernated => 2,
        }
    }

    fn confirm_attachment(&self, proof: &HostSessionProof) {
        {
            let mut attachment = self
                .attachment
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            attachment.confirmed = true;
            if attachment.failure.is_none() {
                attachment.current_proof = Some(proof.clone());
            }
        }
        self.attachment_changed.notify_all();
        self.request_semantic_wake();
    }

    fn clear_current_attachment(&self) {
        let changed = self
            .attachment
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .current_proof
            .take()
            .is_some();
        if changed {
            self.attachment_changed.notify_all();
            // Connection cleanup also runs during worker unwinding. Retire
            // its state without invoking a callback during another panic.
            if !thread::panicking() {
                self.request_semantic_wake();
            }
        }
    }

    fn fail_attachment(&self, message: String) {
        let mut attachment = self
            .attachment
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        attachment.current_proof = None;
        if attachment.failure.is_none() {
            attachment.failure = Some(message);
        }
        drop(attachment);
        self.attachment_changed.notify_all();
    }

    fn wait_until_attached(&self, timeout: Duration) -> Result<(), String> {
        let attachment = self
            .attachment
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let (attachment, _) = self
            .attachment_changed
            .wait_timeout_while(attachment, timeout, |state| {
                !state.confirmed && state.failure.is_none()
            })
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(message) = &attachment.failure {
            Err(message.clone())
        } else if attachment.confirmed {
            Ok(())
        } else {
            Err("timed out waiting for the daemon to attach the terminal".to_owned())
        }
    }

    fn proof(&self) -> Option<HostSessionProof> {
        self.proof
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn pin_proof(&self, proof: &HostSessionProof) -> bool {
        if !proof.is_complete() {
            return false;
        }
        let mut pinned = self
            .proof
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match pinned.as_ref() {
            Some(expected) => expected == proof,
            None => {
                *pinned = Some(proof.clone());
                true
            }
        }
    }
}

#[derive(Debug)]
enum ClientCommand {
    Input(Vec<u8>),
    Paste(String, PasteOrigin),
    Key(KeyInput),
    Mouse(MouseInput),
    Focus(bool),
    Resize(TerminalSize),
    Scroll(TerminalScroll),
    SetTheme(super::TerminalTheme),
    ClearScrollback,
    CopySelection {
        request: uuid::Uuid,
        selection: super::SearchMatch,
    },
    Search {
        request: u64,
        query: String,
        case_sensitive: bool,
    },
    Visibility(TerminalVisibility),
    AcknowledgeOutput(u64),
    AcknowledgeConversation(Instant),
    Hibernate,
    Resume {
        visible: bool,
    },
    ShutdownTerminal(Sender<()>),
    Stop,
}

impl ClientCommand {
    fn operation(&self) -> &'static str {
        match self {
            Self::Input(_) => "write terminal input",
            Self::Paste(..) => "paste into terminal",
            Self::Key(_) => "send terminal key",
            Self::Mouse(_) => "send terminal mouse input",
            Self::Focus(_) => "set terminal focus",
            Self::Resize(_) => "resize terminal",
            Self::Scroll(_) => "scroll terminal",
            Self::SetTheme(_) => "set terminal theme",
            Self::ClearScrollback => "clear terminal scrollback",
            Self::CopySelection { .. } => "copy terminal selection",
            Self::Search { .. } => "search terminal",
            Self::Visibility(_) => "set terminal visibility",
            Self::AcknowledgeOutput(_) => "acknowledge terminal output",
            Self::AcknowledgeConversation(_) => "acknowledge conversation attention",
            Self::Hibernate => "hibernate terminal",
            Self::Resume { .. } => "resume terminal",
            Self::ShutdownTerminal(_) => "shutdown terminal",
            Self::Stop => "detach terminal",
        }
    }

    fn belongs_to_connection(&self, connected_at: Instant) -> bool {
        !matches!(self, Self::AcknowledgeConversation(read_at) if *read_at < connected_at)
    }

    fn into_request(self, terminal_id: TerminalId) -> ClientRequest {
        match self {
            Self::Input(bytes) => ClientRequest::Input { terminal_id, bytes },
            Self::Paste(text, origin) => ClientRequest::Paste {
                terminal_id,
                text,
                origin,
            },
            Self::Key(input) => ClientRequest::Key { terminal_id, input },
            Self::Mouse(input) => ClientRequest::Mouse { terminal_id, input },
            Self::Focus(focused) => ClientRequest::Focus {
                terminal_id,
                focused,
            },
            Self::Resize(size) => ClientRequest::Resize {
                terminal_id,
                size: WireTerminalSize::from(size),
            },
            Self::Scroll(scroll) => ClientRequest::Scroll {
                terminal_id,
                scroll,
            },
            Self::SetTheme(theme) => ClientRequest::SetTheme { terminal_id, theme },
            Self::ClearScrollback => ClientRequest::ClearTerminalScrollback { terminal_id },
            Self::CopySelection { request, selection } => ClientRequest::CopyTerminalSelection {
                terminal_id,
                request,
                selection,
            },
            Self::Search {
                request,
                query,
                case_sensitive,
            } => ClientRequest::SearchTerminal {
                terminal_id,
                request,
                query,
                case_sensitive,
            },
            Self::Visibility(visibility) => ClientRequest::SetVisibility {
                terminal_id,
                visibility,
            },
            Self::AcknowledgeOutput(epoch) => {
                ClientRequest::TerminalAcknowledge { terminal_id, epoch }
            }
            Self::AcknowledgeConversation(_) => ClientRequest::ChatAcknowledge {
                chat_id: terminal_id,
                epoch: 1,
            },
            Self::Hibernate => ClientRequest::Hibernate { terminal_id },
            Self::Resume { visible } => ClientRequest::Resume {
                terminal_id,
                visible,
            },
            Self::ShutdownTerminal(_) => ClientRequest::ShutdownTerminal { terminal_id },
            Self::Stop => ClientRequest::Detach { terminal_id },
        }
    }
}

struct HostedHandleInner {
    terminal_id: TerminalId,
    commands: Sender<ClientCommand>,
    events: Receiver<TerminalEvent>,
    published: Arc<HostedPublishedState>,
    stop: Arc<WorkerStop>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl Drop for HostedHandleInner {
    fn drop(&mut self) {
        self.stop.request();
        let _ = self.commands.try_send(ClientCommand::Stop);
        if let Ok(worker) = self.worker.get_mut()
            && let Some(worker) = worker.take()
            && worker.thread().id() != thread::current().id()
        {
            let _ = worker.join();
        }
    }
}

/// A cloneable client-side attachment to a terminal owned by the cagents daemon.
///
/// Dropping the last clone detaches its daemon connection; explicit
/// [`shutdown`](Self::shutdown) is required to terminate the remote PTY.
#[derive(Clone)]
pub struct HostedTerminalHandle {
    inner: Arc<HostedHandleInner>,
}

impl std::fmt::Debug for HostedTerminalHandle {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("HostedTerminalHandle")
            .field("terminal_id", &self.inner.terminal_id)
            .field("generation", &self.generation())
            .field("proof", &self.proof())
            .finish_non_exhaustive()
    }
}

impl HostedTerminalHandle {
    /// Attaches through the daemon at `socket`, which the caller has already
    /// proved ready; the worker's own connection is the attachment.
    pub fn connect_at(
        socket: impl Into<PathBuf>,
        terminal_id: TerminalId,
        expected_host: Option<HostSessionProof>,
        wake: impl Fn(TerminalWake) + Send + Sync + 'static,
    ) -> Result<Self, HostedTerminalStartError> {
        Self::start(
            TerminalEndpoint::at(socket.into()),
            terminal_id,
            ConnectionIntent::Attach,
            expected_host,
            Arc::new(wake),
        )
    }

    /// Follow the current terminal descriptor and live events from its cursor.
    pub(crate) fn observe_at(
        socket: impl Into<PathBuf>,
        terminal_id: TerminalId,
        expected_host: HostSessionProof,
        wake: impl Fn(TerminalWake) + Send + Sync + 'static,
    ) -> Result<Self, HostedTerminalStartError> {
        Self::start(
            TerminalEndpoint::at(socket.into()),
            terminal_id,
            ConnectionIntent::Observe,
            Some(expected_host),
            Arc::new(wake),
        )
    }

    pub fn attach_or_spawn_at(
        socket: impl Into<PathBuf>,
        session: TerminalSession,
        options: impl Into<TerminalSpawnOptions>,
        expected_host: Option<HostSessionProof>,
        wake: impl Fn(TerminalWake) + Send + Sync + 'static,
    ) -> Result<Self, HostedTerminalStartError> {
        let options = options.into();
        let terminal_id = session.id;
        Self::start(
            TerminalEndpoint::at(socket.into()),
            terminal_id,
            ConnectionIntent::Spawn(Box::new(SpawnIntent { session, options })),
            expected_host,
            Arc::new(wake),
        )
    }

    /// Start from the same connection that proves the terminal daemon ready.
    /// Its first hello carries the terminal's initial resume cursor.
    pub fn attach_or_spawn_ready(
        session: TerminalSession,
        options: impl Into<TerminalSpawnOptions>,
        expected_host: Option<HostSessionProof>,
        wake: impl Fn(TerminalWake) + Send + Sync + 'static,
    ) -> Result<Self, HostedTerminalStartError> {
        if expected_host
            .as_ref()
            .is_some_and(|proof| !proof.is_complete())
        {
            return Err(HostedTerminalStartError::InvalidProof);
        }
        let terminal_id = session.id;
        let options = options.into();
        let endpoint = TerminalEndpoint::ready(
            terminal_id,
            expected_host.clone(),
            options.initially_visible,
        )?;
        Self::start(
            endpoint,
            terminal_id,
            ConnectionIntent::Spawn(Box::new(SpawnIntent { session, options })),
            expected_host,
            Arc::new(wake),
        )
    }

    /// Connect using an explicitly supplied caller scope. Every connection,
    /// including reconnects, authenticates before restoring or mutating a terminal.
    /// The authority is retained opaquely; this adapter never reads the environment.
    pub fn attach_or_spawn_at_with_authority(
        socket: impl Into<PathBuf>,
        session: TerminalSession,
        options: impl Into<TerminalSpawnOptions>,
        expected_host: Option<HostSessionProof>,
        authority: crate::agent_execution::Authority,
        wake: impl Fn(TerminalWake) + Send + Sync + 'static,
    ) -> Result<Self, HostedTerminalStartError> {
        let terminal_id = session.id;
        Self::start(
            TerminalEndpoint::at(socket.into()),
            terminal_id,
            ConnectionIntent::AuthorizedSpawn {
                spawn: Box::new(SpawnIntent {
                    session,
                    options: options.into(),
                }),
                authority,
            },
            expected_host,
            Arc::new(wake),
        )
    }

    fn start(
        endpoint: TerminalEndpoint,
        terminal_id: TerminalId,
        intent: ConnectionIntent,
        expected_host: Option<HostSessionProof>,
        wake: Arc<WakeCallback>,
    ) -> Result<Self, HostedTerminalStartError> {
        if expected_host
            .as_ref()
            .is_some_and(|proof| !proof.is_complete())
        {
            return Err(HostedTerminalStartError::InvalidProof);
        }
        let (command_tx, command_rx) = crossbeam_channel::bounded(COMMAND_CAPACITY);
        let (event_tx, event_rx) = crossbeam_channel::bounded(EVENT_CAPACITY);
        let initially_visible = match &intent {
            ConnectionIntent::Attach | ConnectionIntent::Observe => true,
            ConnectionIntent::Spawn(spawn) | ConnectionIntent::AuthorizedSpawn { spawn, .. } => {
                spawn.options.initially_visible
            }
        };
        let published = Arc::new(HostedPublishedState::new(
            expected_host,
            initially_visible,
            wake,
        ));
        let stop = Arc::new(WorkerStop::default());
        let worker_stop = Arc::clone(&stop);
        let worker_published = Arc::clone(&published);
        let worker = thread::Builder::new()
            .name(format!("hosted-terminal-{terminal_id}"))
            .spawn(move || {
                worker_stop.register_current_thread();
                client_loop(
                    endpoint,
                    terminal_id,
                    intent,
                    command_rx,
                    event_tx,
                    worker_published,
                    worker_stop,
                );
            })
            .map_err(HostedTerminalStartError::Worker)?;

        Ok(Self {
            inner: Arc::new(HostedHandleInner {
                terminal_id,
                commands: command_tx,
                events: event_rx,
                published,
                stop,
                worker: Mutex::new(Some(worker)),
            }),
        })
    }

    pub fn terminal_id(&self) -> TerminalId {
        self.inner.terminal_id
    }

    #[cfg(feature = "ui")]
    pub(crate) fn execution_instance(&self) -> Option<uuid::Uuid> {
        *self
            .inner
            .published
            .execution_instance
            .lock()
            .unwrap_or_else(|p| p.into_inner())
    }

    /// Returns the fenced host identity only after the daemon accepted this terminal.
    pub fn proof(&self) -> Option<HostSessionProof> {
        let confirmed = self
            .inner
            .published
            .attachment
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .confirmed;
        confirmed.then(|| self.inner.published.proof()).flatten()
    }

    /// Why the daemon refused this terminal's attachment for good, if it did.
    /// Unlike a detached snapshot, which a hibernated view also holds, this
    /// is only set by the refusal itself.
    #[cfg(any(test, feature = "test-support"))]
    pub fn attachment_failure(&self) -> Option<String> {
        self.inner
            .published
            .attachment
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .failure
            .clone()
    }

    /// The exact terminal accepted on the current observed connection.
    /// Remembered recovery identity alone does not establish this state.
    pub fn current_attachment(&self) -> Result<Option<HostSessionProof>, String> {
        let attachment = self
            .inner
            .published
            .attachment
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(reason) = &attachment.failure {
            return Err(reason.clone());
        }
        if self.inner.stop.is_requested() {
            return Err("hosted terminal connection stopped".to_owned());
        }
        Ok(attachment.current_proof.clone())
    }

    /// Waits for a successful terminal attach, spawn, or reconnect resume.
    /// Semantic events remain queued for the UI; authenticating the daemon alone
    /// does not confirm that it accepted this terminal.
    pub fn wait_until_attached(&self, timeout: Duration) -> Result<(), String> {
        self.inner.published.wait_until_attached(timeout)
    }

    pub fn snapshot(&self) -> Arc<RenderSnapshot> {
        self.inner.published.snapshot.load_full()
    }

    /// The grid to draw. Unlike [`Self::snapshot`], a hibernated terminal
    /// answers with the last grid it showed instead of a detached marker, so
    /// its pane is not blank while the next frame is on its way. Everything
    /// that reads the terminal's current state still asks `snapshot`.
    pub fn frame(&self) -> Arc<RenderSnapshot> {
        self.inner.published.frame()
    }

    pub fn activity(&self) -> Option<crate::model::TerminalOutputActivity> {
        self.inner.published.activity()
    }

    pub fn agent_activity(&self) -> Option<crate::agent::Activity> {
        *self
            .inner
            .published
            .agent_activity
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    pub fn generation(&self) -> u64 {
        self.inner.published.generation.load(Ordering::Acquire)
    }

    pub fn acknowledge_redraw(&self, observed_generation: u64) {
        self.inner.published.acknowledge(observed_generation);
    }

    pub fn take_observed_output(&self) -> bool {
        self.inner.published.take_observed_output()
    }

    /// Acknowledge the scope even if this terminal never became onscreen.
    pub fn acknowledge_updates(&self) -> Result<(), TerminalSendError> {
        let mut observation = self
            .inner
            .published
            .output_observation
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let epoch = observation.epoch.wrapping_add(1);
        self.try_command(ClientCommand::AcknowledgeOutput(epoch))?;
        observation.epoch = epoch;
        observation.pending = false;
        Ok(())
    }

    /// A person has read the attached conversation. Reattaching never
    /// replays this request with the terminal's output-observation epoch.
    pub fn acknowledge_conversation_attention(&self) -> Result<(), TerminalSendError> {
        let read_at = Instant::now();
        if !matches!(self.current_attachment(), Ok(Some(_))) {
            return Err(TerminalSendError::Closed);
        }
        self.try_command(ClientCommand::AcknowledgeConversation(read_at))
    }

    pub fn events(&self) -> Receiver<TerminalEvent> {
        self.inner.published.begin_event_drain();
        self.inner.events.clone()
    }

    pub fn input(&self, bytes: impl Into<Vec<u8>>) -> Result<(), TerminalSendError> {
        self.try_command(ClientCommand::Input(bytes.into()))
    }

    pub fn paste(
        &self,
        text: impl Into<String>,
        origin: PasteOrigin,
    ) -> Result<(), TerminalSendError> {
        let text = text.into();
        let bytes = text.len();
        let origin_name = match origin {
            PasteOrigin::Clipboard => "clipboard",
            PasteOrigin::Drop => "drop",
        };
        if text.len() > MAX_INPUT_BYTES {
            tracing::debug!(target: "cagents::terminal_input", terminal_id = %self.terminal_id(),
                stage = "hosted_enqueue", origin = origin_name, bytes, outcome = "too_large");
            return Err(TerminalSendError::PasteTooLarge(text.len()));
        }
        let result = self.try_command(ClientCommand::Paste(text, origin));
        tracing::debug!(target: "cagents::terminal_input", terminal_id = %self.terminal_id(),
        stage = "hosted_enqueue", origin = origin_name, bytes,
        outcome = match &result {
            Ok(()) => "queued",
            Err(TerminalSendError::Full) => "full",
            Err(TerminalSendError::Closed) => "closed",
            Err(TerminalSendError::PasteTooLarge(_)) => "too_large",
        });
        result
    }

    pub fn key(&self, key: KeyInput) -> Result<(), TerminalSendError> {
        self.try_command(ClientCommand::Key(key))
    }

    pub fn mouse(&self, mouse: MouseInput) -> Result<(), TerminalSendError> {
        self.try_command(ClientCommand::Mouse(mouse))
    }

    pub fn focus(&self, focused: bool) -> Result<(), TerminalSendError> {
        self.try_command(ClientCommand::Focus(focused))
    }

    pub fn resize(&self, size: TerminalSize) -> Result<(), TerminalSendError> {
        self.try_command(ClientCommand::Resize(size))
    }

    pub fn scroll_lines(&self, delta: isize) -> Result<(), TerminalSendError> {
        self.try_command(ClientCommand::Scroll(TerminalScroll::Lines(delta as i64)))
    }

    pub fn scroll_to_top(&self) -> Result<(), TerminalSendError> {
        self.try_command(ClientCommand::Scroll(TerminalScroll::Top))
    }

    pub fn scroll_to_bottom(&self) -> Result<(), TerminalSendError> {
        self.try_command(ClientCommand::Scroll(TerminalScroll::Bottom))
    }

    pub fn scroll_to_row(&self, row: u64) -> Result<(), TerminalSendError> {
        self.try_command(ClientCommand::Scroll(TerminalScroll::Row(row)))
    }

    pub fn set_theme(&self, theme: super::TerminalTheme) -> Result<(), TerminalSendError> {
        self.try_command(ClientCommand::SetTheme(theme))
    }

    pub fn search(
        &self,
        request: u64,
        query: String,
        case_sensitive: bool,
    ) -> Result<(), TerminalSendError> {
        self.try_command(ClientCommand::Search {
            request,
            query,
            case_sensitive,
        })
    }
    pub fn clear_scrollback(&self) -> Result<(), TerminalSendError> {
        self.try_command(ClientCommand::ClearScrollback)
    }
    pub fn copy_selection(
        &self,
        request: uuid::Uuid,
        selection: super::SearchMatch,
    ) -> Result<(), TerminalSendError> {
        self.try_command(ClientCommand::CopySelection { request, selection })
    }

    pub fn hide(&self) -> Result<(), TerminalSendError> {
        self.try_command(ClientCommand::Visibility(TerminalVisibility::Hidden))?;
        self.inner.published.set_visible(false);
        Ok(())
    }

    pub fn reveal(&self) -> Result<(), TerminalSendError> {
        let previous = self.inner.published.desired_visibility();
        // A visible peer may let the daemon answer immediately with its retained
        // grid. Open the local gate before that response can reach this client.
        self.inner.published.set_visible(true);
        if let Err(error) = self.try_command(ClientCommand::Visibility(TerminalVisibility::Visible))
        {
            self.inner.published.set_visibility(previous);
            return Err(error);
        }
        Ok(())
    }

    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn visibility(&self) -> TerminalVisibility {
        self.inner.published.desired_visibility()
    }

    /// Ends the connection for good, as giving up on a lost daemon does.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn stop_for_test(&self) {
        self.inner.stop.request();
    }

    /// A stopped surface with an authenticated receipt for reducer fixtures.
    /// Framed-socket tests exercise transport authentication separately.
    #[cfg(all(feature = "ui", any(test, feature = "test-support")))]
    pub(crate) fn set_worker_receipt_for_test(&self, owner: &HostSessionProof, worker: uuid::Uuid) {
        self.inner.stop.request();
        assert!(self.inner.published.pin_proof(owner));
        assert!(self.inner.published.observe_worker(worker));
        self.inner.published.confirm_attachment(owner);
    }

    pub fn hibernate(&self) -> Result<(), TerminalSendError> {
        self.try_command(ClientCommand::Hibernate)?;
        self.inner.published.hibernate();
        // Stop can race the command's publication. A terminated worker cannot
        // service the expiration, so do not leave a placeholder behind it.
        if self.inner.stop.is_requested() {
            self.inner.published.retained.store(None);
        }
        Ok(())
    }

    pub fn restore(&self, visible: bool) -> Result<(), TerminalSendError> {
        let previous = self.inner.published.desired_visibility();
        self.inner.published.set_visible(visible);
        if let Err(error) = self.try_command(ClientCommand::Resume { visible }) {
            self.inner.published.set_visibility(previous);
            return Err(error);
        }
        Ok(())
    }

    pub fn shutdown(&self) -> Result<(), TerminalSendError> {
        let (completed_tx, completed_rx) = crossbeam_channel::bounded(1);
        self.try_command(ClientCommand::ShutdownTerminal(completed_tx))?;
        completed_rx
            .recv_timeout(Duration::from_secs(5))
            .map_err(|_| TerminalSendError::Closed)
    }

    fn try_command(&self, command: ClientCommand) -> Result<(), TerminalSendError> {
        if self.inner.stop.is_requested() {
            return Err(TerminalSendError::Closed);
        }
        self.inner
            .commands
            .try_send(command)
            .map_err(|error| match error {
                TrySendError::Full(_) => TerminalSendError::Full,
                TrySendError::Disconnected(_) => TerminalSendError::Closed,
            })
    }
}

#[derive(Clone, Debug)]
enum ConnectionIntent {
    Attach,
    Observe,
    Spawn(Box<SpawnIntent>),
    AuthorizedSpawn {
        spawn: Box<SpawnIntent>,
        authority: crate::agent_execution::Authority,
    },
}

#[derive(Clone, Debug)]
struct SpawnIntent {
    session: TerminalSession,
    options: TerminalSpawnOptions,
}

impl SpawnIntent {
    fn matches_source(&self, current: &TerminalSession) -> bool {
        // Runtime continuity, transcript location and resume hints can evolve.
        current.id == self.session.id
            && current.launch == self.session.launch
            && current.owned_codex_listener == self.session.owned_codex_listener
            && current.recovery_origin == self.session.recovery_origin
            && current.predecessor == self.session.predecessor
    }
}

#[derive(Debug)]
enum PendingRequest {
    Attach,
    Spawn,
    Snapshot,
    Acknowledge,
    ConversationRead,
    Command(&'static str),
    // QueueFull for these commands proves no PTY input was admitted. Keep the
    // type of the original request, rather than classifying an operation label.
    Input(&'static str),
    Hibernate,
    Shutdown(Sender<()>),
}
/// Returns the per-user daemon socket, starting the sibling `cagentsd` if necessary.
///
/// Startup has a bounded base allowance, extended per session for upgrade
/// restoration. The same allowance bounds authentication to a daemon started
/// by this call or another launcher. On systemd hosts the daemon runs in its own
/// user scope, keeping UI cgroup shutdown and memory-pressure kills away from
/// hosted sessions. Other hosts retain the detached process-group fallback.
pub fn ensure_daemon_ready() -> Result<PathBuf, HostedTerminalStartError> {
    ensure_daemon_ready_for(crate::notifications::Application::Cagents)
}

/// [`ensure_daemon_ready`] for a caller that goes on to talk to the daemon:
/// the connection that proved it ready is the one returned, so the caller
/// doesn't connect and handshake again.
pub fn connect_ready_daemon() -> Result<ReadyDaemon, HostedTerminalStartError> {
    connect_ready_daemon_for(crate::notifications::Application::Cagents)
}

pub fn existing_daemon_socket_path() -> io::Result<PathBuf> {
    match crate::device::existing_socket_path()? {
        Some(socket) => Ok(socket),
        None => daemon_socket_path(),
    }
}

pub fn ensure_daemon_ready_for(
    application: crate::notifications::Application,
) -> Result<PathBuf, HostedTerminalStartError> {
    prove_daemon_ready(application, &DaemonConnect::default()).map(|(socket, _)| socket)
}

/// [`connect_ready_daemon`] on behalf of `application`.
pub fn connect_ready_daemon_for(
    application: crate::notifications::Application,
) -> Result<ReadyDaemon, HostedTerminalStartError> {
    let (socket, handshake) = prove_daemon_ready(application, &DaemonConnect::default())?;
    let client = match handshake {
        Some(handshake) => ControlClient::from_handshake(handshake, PROTOCOL_VERSION),
        // Nothing proved a remote device's daemon ready, so this connection
        // is the first to reach it.
        None => ControlClient::connect(&socket).map_err(HostedTerminalStartError::Connect)?,
    };
    Ok(ReadyDaemon { socket, client })
}

struct TerminalEndpoint {
    socket: PathBuf,
    first_handshake: Option<DaemonHandshake>,
}

impl TerminalEndpoint {
    fn at(socket: PathBuf) -> Self {
        Self {
            socket,
            first_handshake: None,
        }
    }

    fn ready(
        terminal_id: TerminalId,
        expected_host: Option<HostSessionProof>,
        initially_visible: bool,
    ) -> Result<Self, HostedTerminalStartError> {
        let connect = DaemonConnect {
            expected_host,
            resume: vec![ResumeCursor {
                terminal_id,
                generation: if initially_visible {
                    0
                } else {
                    SUPPRESS_GRID_REPLAY
                },
                event_sequence: 0,
            }],
        };
        let (socket, first_handshake) =
            prove_daemon_ready(crate::notifications::Application::Cagents, &connect)?;
        Ok(Self {
            socket,
            first_handshake,
        })
    }
}

/// The daemon socket and, unless the daemon is a remote device's whose
/// readiness this process doesn't prove, the connection that proved it ready.
fn prove_daemon_ready(
    application: crate::notifications::Application,
    connect: &DaemonConnect,
) -> Result<(PathBuf, Option<DaemonHandshake>), HostedTerminalStartError> {
    let socket = daemon_socket_path().map_err(HostedTerminalStartError::SocketPath)?;
    let handshake = if crate::instance::window_restore_policy()
        == crate::instance::WindowRestorePolicy::ExistingOnly
    {
        // Background readers and model publishers share this boundary. A
        // recovery window cannot turn an ordinary reconnect into a new daemon.
        verify_daemon_protocol(connect.connect_socket(&socket, |_| Ok(())))
    } else if crate::device::is_remote() {
        return Ok((socket, None));
    } else {
        ensure_daemon_ready_at(&socket, application, connect)
    };
    match handshake {
        Ok(handshake) => Ok((socket, Some(handshake))),
        // A parked update can answer Connect before granting terminal
        // resume. Keep the hosted worker's bounded retry for that refusal.
        Err(HostedTerminalStartError::HostProtocol(ControlError::Remote {
            code: ProtocolErrorCode::TerminalUnavailable,
            retryable: true,
            message,
        })) if !connect.resume.is_empty() && message == super::ipc::UPDATE_RESTORING_TERMINALS => {
            Ok((socket, None))
        }
        Err(error) => Err(error),
    }
}

/// [`connect_ready_daemon`] for provider activation requested by a person,
/// after an attach-only recovery. Its transport is separate from the
/// window's automatic read-only readers.
pub fn connect_ready_daemon_for_explicit_action() -> Result<ReadyDaemon, HostedTerminalStartError> {
    if let Some(socket) = crate::device::socket_path_for_explicit_action()
        .map_err(HostedTerminalStartError::SocketPath)?
    {
        // Nothing proves a selected device's daemon ready, so this
        // connection is the first to reach it.
        let client = crate::control::ControlClient::connect(&socket)
            .map_err(HostedTerminalStartError::Connect)?;
        return Ok(ReadyDaemon { socket, client });
    }
    let socket = daemon_socket_path().map_err(HostedTerminalStartError::SocketPath)?;
    let handshake = ensure_daemon_ready_at(
        &socket,
        crate::notifications::Application::Cagents,
        &DaemonConnect::default(),
    )?;
    let client = ControlClient::from_handshake(handshake, PROTOCOL_VERSION);
    Ok(ReadyDaemon { socket, client })
}

/// Proves the daemon at `socket` ready, starting it if nothing listens there,
/// and returns the connection whose handshake proved it.
fn ensure_daemon_ready_at(
    socket: &Path,
    application: crate::notifications::Application,
    connect: &DaemonConnect,
) -> Result<DaemonHandshake, HostedTerminalStartError> {
    match connect_existing_daemon(socket, Instant::now(), connect) {
        Ok(Some(handshake)) => return Ok(handshake),
        Ok(None) => {}
        Err(error) => {
            if application == crate::notifications::Application::Ceditor
                && matches!(error, HostedTerminalStartError::HostIncompatible { .. })
            {
                let executable = crate::process::current_executable()
                    .map_err(HostedTerminalStartError::CurrentExecutable)?;
                validate_editor_daemon_installation(&executable)?;
            }
            return Err(error);
        }
    }

    refuse_update_launch(socket)?;

    let current_exe = crate::process::current_executable()
        .map_err(HostedTerminalStartError::CurrentExecutable)?;
    if application == crate::notifications::Application::Ceditor {
        validate_editor_daemon_installation(&current_exe)?;
    }
    let daemon_binary = crate::companion::Product::Daemon
        .beside(&current_exe)
        .map_err(|_| HostedTerminalStartError::HostBinaryMissing(current_exe))?;
    if !daemon_binary.is_file() {
        return Err(HostedTerminalStartError::HostBinaryMissing(daemon_binary));
    }
    #[cfg(target_os = "macos")]
    let timeout = crate::upgrade::handoff::startup_timeout_for(&daemon_binary)
        .map_err(HostedTerminalStartError::HostStartup)?;
    #[cfg(not(target_os = "macos"))]
    let timeout = crate::upgrade::handoff::startup_timeout()
        .map_err(HostedTerminalStartError::HostStartup)?;

    // User scopes execute the command locally and preserve explicitly
    // forwarded descriptors, including both update admission and inventory.
    // Recovery authority belongs to the verified daemon itself. A scope
    // launcher must never receive or relay its receipt and continuous fences.
    let recovery = crate::upgrade::recovery::has_inherited_receipt()
        .map_err(|error| HostedTerminalStartError::HostStartup(error.to_string()))?;
    let scoped = systemd_user_manager_available() && !recovery;
    // A daemon started here would refuse to serve data that a daemon in
    // another runtime directory already serves, and exit with its reason on
    // a standard error nobody reads. Say why before starting it, and again if
    // it exits for that reason after all.
    refuse_state_served_elsewhere(socket)?;
    start_and_verify_daemon_at(socket, timeout, &daemon_binary, scoped, connect, |scoped| {
        spawn_daemon(&daemon_binary, application, scoped)
    })
    // However the start failed, as a daemon that exited or, under a service
    // manager, one that never became ready.
    .or_else(|error| {
        refuse_state_served_elsewhere(socket).inspect_err(|_| {
            tracing::warn!(%error, "the daemon did not start; another one serves this data");
        })?;
        Err(error)
    })
}

fn refuse_state_served_elsewhere(socket: &Path) -> Result<(), HostedTerminalStartError> {
    match crate::instance::state_claim::daemon_served_elsewhere(
        &socket.with_file_name("cagentsd.lock"),
    ) {
        Ok(None) => Ok(()),
        Ok(Some(refusal)) => Err(HostedTerminalStartError::StateServedElsewhere(refusal)),
        // The daemon decides for itself; a claim this cannot read only loses
        // the explanation.
        Err(error) => {
            tracing::warn!(%error, "could not read which daemon serves this instance's data");
            Ok(())
        }
    }
}

/// A bound listener may still be restoring. A full backlog and a slow hello
/// both draw from the same restoration allowance counted from connect start.
fn connect_existing_daemon(
    socket: &Path,
    started: Instant,
    connect: &DaemonConnect,
) -> Result<Option<DaemonHandshake>, HostedTerminalStartError> {
    // A restore may consume the checkpoint before the dial or hello completes.
    let mut inventory = StartupInventory::capture().ok();
    let mut dial = connect_until(socket, started + DAEMON_READY_TIMEOUT, || false);
    let mut extended_deadline = None;
    let extend = dial
        .as_ref()
        .is_err_and(|error| error.kind() == io::ErrorKind::TimedOut);
    #[cfg(target_os = "macos")]
    let selected = if dial.as_ref().is_err_and(|error| {
        matches!(
            error.kind(),
            io::ErrorKind::ConnectionRefused | io::ErrorKind::TimedOut
        )
    }) {
        crate::update::selected_listener_startup(socket, None)
    } else {
        None
    };
    #[cfg(target_os = "macos")]
    let extend = extend || selected.is_some();
    if extend {
        refuse_update_launch(socket)?;
        let deadline = startup_restore_deadline(started, inventory.take());
        #[cfg(not(target_os = "macos"))]
        let result = connect_until(socket, deadline, || false);
        #[cfg(target_os = "macos")]
        let (deadline, result) = match selected {
            Some((owner, allowance)) => {
                let deadline = deadline + allowance;
                (deadline, connect_until_with_owner(socket, deadline, &owner))
            }
            None => (deadline, connect_until(socket, deadline, || false)),
        };
        dial = result;
        if dial
            .as_ref()
            .is_err_and(|error| error.kind() == io::ErrorKind::TimedOut)
        {
            refuse_update_launch(socket)?;
        }
        extended_deadline = Some(deadline);
    }
    match dial {
        Ok(stream) => {
            #[cfg(target_os = "macos")]
            let allowance = startup_allowance_for_stream(socket, &stream);
            #[cfg(not(target_os = "macos"))]
            let allowance = || Duration::ZERO;
            verify_startup_stream(socket, stream, connect, |stream| match extended_deadline {
                Some(deadline) => connect.connect_with_startup_budget(
                    stream,
                    deadline.max(started + STARTUP_BASE + allowance()),
                ),
                None => startup_hello_with_allowance(
                    connect, stream, started, started, inventory, allowance,
                ),
            })
            .map(Some)
        }
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            ) =>
        {
            Ok(None)
        }
        Err(source) => Err(HostedTerminalStartError::HostSocket {
            path: socket.to_owned(),
            source,
        }),
    }
}

fn startup_restore_deadline(started: Instant, inventory: Option<StartupInventory>) -> Instant {
    started
        + inventory
            .and_then(|inventory| inventory.timeout().ok())
            .unwrap_or(STARTUP_BASE)
}

#[cfg(target_os = "macos")]
fn startup_allowance_for_stream<'a>(
    socket: &'a Path,
    stream: &UnixStream,
) -> impl FnOnce() -> Duration + use<'a> {
    let peer = crate::daemon::peer_credentials(stream).ok();
    move || {
        peer.and_then(|peer| crate::update::selected_listener_startup(socket, Some(peer)))
            .map_or(Duration::ZERO, |(_, allowance)| allowance)
    }
}

fn startup_hello_with_allowance(
    connect: &DaemonConnect,
    stream: UnixStream,
    started: Instant,
    deadline_floor: Instant,
    inventory: Option<StartupInventory>,
    allowance: impl FnOnce() -> Duration,
) -> Result<DaemonHandshake, ControlError> {
    connect.connect_with_startup_deadline(stream, || {
        deadline_floor.max(startup_restore_deadline(started, inventory) + allowance())
    })
}

fn validate_editor_daemon_installation(executable: &Path) -> Result<(), HostedTerminalStartError> {
    let editor_result = (|| {
        crate::instance::validate_editor_daemon_version(executable)?;
        if crate::install_guard::staged_owner_bin(
            executable,
            false,
            #[cfg(target_os = "macos")]
            None,
        )?
        .is_some()
        {
            return Err(io::Error::other(
                "Finish the staged Cagents update to connect Ceditor review alerts.",
            ));
        }
        Ok(())
    })();
    editor_result.map_err(HostedTerminalStartError::EditorInstallation)
}

/// The daemon binds its listener before restoring retained sessions and
/// accepts clients only once restoration finishes, so a connected socket
/// proves the reservation, not service. The handshake therefore shares the
/// startup allowance: an ordinary five-second reply budget turned a restore of
/// 34 sessions that took 5.5 s into a failed `daemon start` (#2400).
fn start_and_verify_daemon_at(
    socket: &Path,
    timeout: Duration,
    daemon_binary: &Path,
    scoped: bool,
    connect: &DaemonConnect,
    launch: impl FnMut(bool) -> io::Result<Child>,
) -> Result<DaemonHandshake, HostedTerminalStartError> {
    let started = Instant::now();
    let deadline = started + timeout;
    let connection = start_daemon_at(socket, timeout, daemon_binary, scoped, launch);
    #[cfg(target_os = "macos")]
    if matches!(
        &connection,
        Err(HostedTerminalStartError::HostReadyTimeout { .. })
    ) {
        refuse_update_launch(socket)?;
        if let Some((owner, allowance)) = crate::update::selected_listener_startup(socket, None) {
            let deadline = deadline.max(started + STARTUP_BASE + allowance);
            return join_selected_daemon(socket, &owner, started, deadline, connect);
        }
    }
    let stream = connection?;
    #[cfg(target_os = "macos")]
    let allowance = startup_allowance_for_stream(socket, &stream);
    verify_startup_stream(socket, stream, connect, |stream| {
        #[cfg(target_os = "macos")]
        {
            // The winner may be the selected recovery daemon while our own
            // companion (for example Ceditor's) has no selected inventory.
            startup_hello_with_allowance(
                connect,
                stream,
                started,
                deadline,
                StartupInventory::capture().ok(),
                allowance,
            )
        }
        #[cfg(not(target_os = "macos"))]
        connect.connect_until(stream, deadline)
    })
}

#[cfg(any(
    target_os = "macos",
    all(test, not(any(feature = "host", feature = "ui")))
))]
fn join_selected_daemon(
    socket: &Path,
    owner: &crate::pinned_process::PinnedProcess,
    started: Instant,
    deadline: Instant,
    connect: &DaemonConnect,
) -> Result<DaemonHandshake, HostedTerminalStartError> {
    let stream = connect_until_with_owner(socket, deadline, owner).map_err(|source| {
        if source.kind() == io::ErrorKind::TimedOut {
            HostedTerminalStartError::HostReadyTimeout {
                path: socket.to_owned(),
                timeout: deadline.duration_since(started),
            }
        } else {
            HostedTerminalStartError::HostSocket {
                path: socket.to_owned(),
                source,
            }
        }
    })?;
    // The selected daemon can consume its recovery evidence before accepting
    // the connection. Carry the admitted deadline into hello.
    verify_startup_stream(socket, stream, connect, |stream| {
        connect.connect_with_startup_budget(stream, deadline)
    })
}

fn launch_is_updating(socket: &Path) -> Result<bool, HostedTerminalStartError> {
    crate::instance::daemon_launch_is_updating(socket)
        .map_err(|error| HostedTerminalStartError::HostStartup(error.to_string()))
}

fn refuse_update_launch(socket: &Path) -> Result<(), HostedTerminalStartError> {
    if launch_is_updating(socket)? {
        return Err(HostedTerminalStartError::UpdateInProgress(
            crate::instance::UpdateInProgress,
        ));
    }
    Ok(())
}

fn verify_startup_stream(
    socket: &Path,
    stream: UnixStream,
    connect: &DaemonConnect,
    handshake: impl FnOnce(UnixStream) -> Result<DaemonHandshake, ControlError>,
) -> Result<DaemonHandshake, HostedTerminalStartError> {
    // A serving daemon remains usable during review. An ordinary reader of
    // an update's bound-but-unready listener gets the normal handshake budget;
    // only an admitted/inherited launch may need checkpoint restoration time.
    let client = if launch_is_updating(socket)? {
        // An update's listener that doesn't answer yet is still restoring
        // the daemon the update is installing, as one that isn't listening
        // yet would be, so the caller hears that cagents is updating.
        return verify_daemon_protocol(connect.connect(stream)).map_err(updating_listener_error);
    } else {
        #[cfg(feature = "ui")]
        let health_request = crate::daemon_health::begin();
        let client = handshake(stream);
        // A serving daemon that took the connection and never answered is
        // as unresponsive as one that ignores a request, so the window says
        // so and offers its restart. An update's listener is left out: it
        // may still be restoring, and is not yet the daemon to restart.
        #[cfg(feature = "ui")]
        crate::daemon_health::connection(socket, &client, health_request);
        client
    };
    verify_daemon_protocol(client)
}

/// An update's listener that took the connection and did not answer it is
/// the update still in progress, not a hung daemon to restart.
fn updating_listener_error(error: HostedTerminalStartError) -> HostedTerminalStartError {
    match error {
        HostedTerminalStartError::HostProtocol(crate::control::ControlError::ReplyTimeout {
            ..
        }) => HostedTerminalStartError::UpdateInProgress(crate::instance::UpdateInProgress),
        error => error,
    }
}

fn verify_daemon_protocol(
    client: Result<DaemonHandshake, ControlError>,
) -> Result<DaemonHandshake, HostedTerminalStartError> {
    client.map_err(|error| match error {
        crate::control::ControlError::UnsupportedVersion { actual } => {
            HostedTerminalStartError::HostIncompatible { actual }
        }
        error => HostedTerminalStartError::HostProtocol(error),
    })
}

fn start_daemon_at(
    socket: &Path,
    timeout: Duration,
    daemon_binary: &Path,
    mut scoped: bool,
    mut launch: impl FnMut(bool) -> io::Result<Child>,
) -> Result<UnixStream, HostedTerminalStartError> {
    let launch_error = |source| HostedTerminalStartError::LaunchHost {
        path: daemon_binary.to_owned(),
        source,
    };
    let mut child = match launch(scoped) {
        Ok(child) => child,
        Err(source) if scoped => {
            tracing::warn!(%source, "could not launch daemon user scope; using process-group fallback");
            scoped = false;
            launch(false).map_err(launch_error)?
        }
        Err(source) => return Err(launch_error(source)),
    };
    let started = Instant::now();
    let result = loop {
        let status = match child.try_wait() {
            Ok(status) => status,
            Err(error) => break Err(HostedTerminalStartError::HostStartup(error.to_string())),
        };
        match daemon_startup_ready(socket, timeout, started.elapsed(), status) {
            Ok(Some(stream)) => break Ok(stream),
            Ok(None) => thread::sleep(
                DAEMON_READY_POLL_INTERVAL.min(timeout.saturating_sub(started.elapsed())),
            ),
            // A user manager may disappear or reject transient units after
            // our availability check. Fall back only after the launcher has
            // exited and no concurrent daemon owns the lease. Never terminate
            // an existing daemon or retry while restoration owns its lease.
            Err(HostedTerminalStartError::HostExited { status, .. })
                if scoped && started.elapsed() < timeout =>
            {
                tracing::warn!(%status, "daemon user scope exited before readiness; using process-group fallback");
                scoped = false;
                let _ = child.wait();
                child = match launch(false) {
                    Ok(child) => child,
                    Err(source) => break Err(launch_error(source)),
                };
            }
            Err(error) => break Err(error),
        }
    };
    let _ = thread::Builder::new()
        .name("cagentsd-reaper".into())
        .spawn(move || {
            let _ = child.wait();
        });
    result
}

fn systemd_user_manager_available() -> bool {
    // The private manager socket exists independently of a graphical session's
    // D-Bus environment. No shell or global systemd environment is involved.
    cfg!(target_os = "linux")
        && std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .is_some_and(|runtime| runtime.join("systemd/private").exists())
}

fn daemon_launch_command(
    daemon_binary: &Path,
    application: crate::notifications::Application,
    scoped: bool,
) -> Command {
    let mut command = if scoped {
        let mut command = Command::new("systemd-run");
        command.args([
            "--user",
            "--scope",
            "--quiet",
            "--collect",
            "--expand-environment=no",
        ]);
        // Scope names are per launch rather than per installation: detached
        // provider/terminal holders can outlive their daemon during upgrades.
        command.arg(format!("--unit=cagentsd-{}", uuid::Uuid::new_v4()));
        command.arg("--").arg(daemon_binary);
        command
    } else {
        Command::new(daemon_binary)
    };
    crate::install_guard::sanitize_child_environment(&mut command);
    if application == crate::notifications::Application::Ceditor {
        command.arg(crate::instance::CEDITOR_NOTIFICATION_ARGUMENT);
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        // A scope executes locally, preserving this exact sanitized environment
        // instead of inheriting stale variables from the user service manager.
        .env_remove(crate::instance::UI_LAUNCH_HANDSHAKE_ENV)
        .env_remove(crate::instance::UI_LAUNCH_RECOVERY_PROGRESS_ENV)
        .env_remove(crate::instance::DEVELOPMENT_UI_LOG_ENV);
    command
}

fn spawn_daemon(
    daemon_binary: &Path,
    application: crate::notifications::Application,
    scoped: bool,
) -> io::Result<Child> {
    let mut command = daemon_launch_command(daemon_binary, application, scoped);
    // SAFETY: the hook performs only the close_range syscall before exec.
    unsafe {
        command.pre_exec(crate::daemon::seal_inherited_descriptors);
    }
    crate::instance::inherit_daemon_fence(&mut command)?;
    crate::daemon::lease_handoff::inherit_target_daemon_lease(&mut command)?;
    command.spawn()
}

fn daemon_startup_ready(
    socket: &Path,
    timeout: Duration,
    elapsed: Duration,
    child_status: Option<ExitStatus>,
) -> Result<Option<UnixStream>, HostedTerminalStartError> {
    let started = Instant::now();
    let remaining = timeout.saturating_sub(elapsed);
    match connect_until(
        socket,
        started + remaining.min(DAEMON_READY_TIMEOUT),
        || false,
    ) {
        Ok(stream) => return Ok(Some(stream)),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound
                    | io::ErrorKind::ConnectionRefused
                    | io::ErrorKind::TimedOut
            ) => {}
        Err(source) => {
            return Err(HostedTerminalStartError::HostSocket {
                path: socket.to_owned(),
                source,
            });
        }
    }
    refuse_update_launch(socket)?;
    if let Some(status) = child_status {
        // A concurrent launch can win the lease while our child exits. Its
        // listener may not be bound yet; the lease proves its ownership.
        if crate::daemon::lease_handoff::has_inherited_lease()
            .map_err(|error| HostedTerminalStartError::HostStartup(error.to_string()))?
            || !crate::daemon::HostLease::is_held_at(socket)
                .map_err(|error| HostedTerminalStartError::HostStartup(error.to_string()))?
        {
            return Err(HostedTerminalStartError::HostExited {
                path: socket.to_owned(),
                status,
            });
        }
    }
    if started.elapsed() >= remaining {
        return Err(HostedTerminalStartError::HostReadyTimeout {
            path: socket.to_owned(),
            timeout,
        });
    }
    Ok(None)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ConnectionEnd {
    Retry,
    Stop,
}

#[derive(Debug)]
enum ServerRead {
    Envelope(Box<ServerEnvelope>),
    Closed,
}

/// One blocking reader owns the socket clone. The client loop selects between
/// its bounded inbox and the command channel, so a quiet daemon can never delay
/// keyboard input. The bounded channel is allocated once per connection rather
/// than once per frame.
struct ConnectionIo {
    writer: UnixStream,
    codec: FrameCodec,
    incoming: Option<Receiver<ServerRead>>,
    reader: Option<JoinHandle<()>>,
}

impl ConnectionIo {
    fn new(writer: UnixStream, terminal_id: TerminalId) -> io::Result<Self> {
        writer.set_read_timeout(None)?;
        let mut reader_stream = writer.try_clone()?;
        let (incoming_tx, incoming_rx) = crossbeam_channel::bounded(EVENT_CAPACITY);
        let reader = thread::Builder::new()
            .name(format!("hosted-terminal-reader-{terminal_id}"))
            .spawn(move || {
                let mut codec = FrameCodec::new(MAX_FRAME_BYTES);
                loop {
                    let message = match codec.read::<ServerEnvelope>(&mut reader_stream) {
                        Ok(Some(envelope)) => ServerRead::Envelope(Box::new(envelope)),
                        Ok(None) | Err(_) => ServerRead::Closed,
                    };
                    let closed = matches!(message, ServerRead::Closed);
                    if incoming_tx.send(message).is_err() || closed {
                        return;
                    }
                }
            })?;
        Ok(Self {
            writer,
            codec: FrameCodec::new(MAX_FRAME_BYTES),
            incoming: Some(incoming_rx),
            reader: Some(reader),
        })
    }

    fn writer(&mut self) -> (&mut UnixStream, &mut FrameCodec) {
        (&mut self.writer, &mut self.codec)
    }

    fn incoming(&self) -> &Receiver<ServerRead> {
        self.incoming
            .as_ref()
            .expect("connection inbox exists until close")
    }

    fn close(&mut self) {
        // Dropping the inbox releases a reader blocked on its bounded send;
        // shutting down the socket releases one blocked in `read_frame`.
        self.incoming.take();
        let _ = self.writer.shutdown(Shutdown::Both);
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}

impl Drop for ConnectionIo {
    fn drop(&mut self) {
        self.close();
    }
}

#[derive(Debug)]
enum ClientWork {
    Stop,
    Acknowledge,
    RetainedExpired,
    Command(ClientCommand),
    Server(Box<ServerEnvelope>),
    CommandsClosed,
    ServerClosed,
}

fn wait_for_client_work(
    stop: &WorkerStop,
    commands: &Receiver<ClientCommand>,
    incoming: &Receiver<ServerRead>,
    published: &HostedPublishedState,
) -> ClientWork {
    let expiration = published.retained_expiration();
    crossbeam_channel::select_biased! {
        recv(stop.notification()) -> _ => ClientWork::Stop,
        recv(published.acknowledgement_rx) -> _ => ClientWork::Acknowledge,
        recv(expiration) -> _ => ClientWork::RetainedExpired,
        recv(commands) -> command => match command {
            Ok(command) => ClientWork::Command(command),
            Err(_) => ClientWork::CommandsClosed,
        },
        recv(incoming) -> message => server_work(message),
    }
}

fn wait_for_server_or_stop(
    stop: &WorkerStop,
    incoming: &Receiver<ServerRead>,
    published: &HostedPublishedState,
) -> ClientWork {
    let expiration = published.retained_expiration();
    crossbeam_channel::select_biased! {
        recv(stop.notification()) -> _ => ClientWork::Stop,
        recv(published.acknowledgement_rx) -> _ => ClientWork::Acknowledge,
        recv(expiration) -> _ => ClientWork::RetainedExpired,
        recv(incoming) -> message => server_work(message),
    }
}

fn server_work(message: Result<ServerRead, crossbeam_channel::RecvError>) -> ClientWork {
    match message {
        Ok(ServerRead::Envelope(envelope)) => ClientWork::Server(envelope),
        Ok(ServerRead::Closed) | Err(_) => ClientWork::ServerClosed,
    }
}

struct ConnectionContext<'a> {
    socket: &'a Path,
    terminal_id: TerminalId,
    intent: &'a ConnectionIntent,
    commands: &'a Receiver<ClientCommand>,
    events: &'a Sender<TerminalEvent>,
    published: &'a HostedPublishedState,
    stop: &'a WorkerStop,
}

fn client_loop(
    mut endpoint: TerminalEndpoint,
    terminal_id: TerminalId,
    intent: ConnectionIntent,
    commands: Receiver<ClientCommand>,
    events: Sender<TerminalEvent>,
    published: Arc<HostedPublishedState>,
    stop: Arc<WorkerStop>,
) {
    let mut reconnect_delay = INITIAL_RECONNECT_DELAY;
    let mut carried = None;
    let mut reconnect_started = None;
    let connection = ConnectionContext {
        socket: &endpoint.socket,
        terminal_id,
        intent: &intent,
        commands: &commands,
        events: &events,
        published: &published,
        stop: &stop,
    };
    loop {
        published.expire_retained(Instant::now());
        if stop.is_requested() {
            break;
        }
        let end = serve_connection(
            &connection,
            endpoint.first_handshake.take(),
            &mut carried,
            || {
                reconnect_started = None;
                reconnect_delay = INITIAL_RECONNECT_DELAY;
            },
        );
        published.invalidate_activity();
        let _ = published.observe_agent_activity(&events, None);
        match end {
            ConnectionEnd::Stop => break,
            ConnectionEnd::Retry => {
                let started = reconnect_started.get_or_insert_with(Instant::now);
                if started.elapsed() >= DAEMON_READY_TIMEOUT {
                    reject_handshake(
                        &events,
                        &published,
                        &stop,
                        ProtocolError::new(
                            ProtocolErrorCode::InvalidRequest,
                            "daemon connection was lost; rediscovery is required before this terminal can continue",
                            false,
                        ),
                    );
                    break;
                }
            }
        }

        if wait_before_reconnect(&stop, &commands, &mut carried, reconnect_delay)
            == ConnectionEnd::Stop
        {
            break;
        }
        reconnect_delay = (reconnect_delay * 2).min(MAX_RECONNECT_DELAY);
    }
    // Fence command submission before dropping the semantic sender. Argument
    // destruction otherwise disconnects `events` before `commands`, briefly
    // accepting input after consumers already observed permanent termination.
    stop.request();
    published.retained.store(None);
    published.fail_attachment("hosted terminal connection stopped".to_owned());
}

fn wait_before_reconnect(
    stop: &WorkerStop,
    commands: &Receiver<ClientCommand>,
    carried: &mut Option<ClientCommand>,
    reconnect_delay: Duration,
) -> ConnectionEnd {
    if stop.is_requested() {
        return ConnectionEnd::Stop;
    }
    if carried.is_some() {
        return if stop.wait_timeout(reconnect_delay) {
            ConnectionEnd::Stop
        } else {
            ConnectionEnd::Retry
        };
    }
    match commands.recv_timeout(reconnect_delay) {
        Ok(ClientCommand::Stop) | Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
            ConnectionEnd::Stop
        }
        Ok(command) => {
            *carried = Some(command);
            if stop.is_requested() {
                ConnectionEnd::Stop
            } else {
                ConnectionEnd::Retry
            }
        }
        Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
            if stop.is_requested() {
                ConnectionEnd::Stop
            } else {
                ConnectionEnd::Retry
            }
        }
    }
}
fn coalesce_client_scroll_command(
    command: ClientCommand,
    commands: &Receiver<ClientCommand>,
    carried: &mut Option<ClientCommand>,
) -> ClientCommand {
    let ClientCommand::Scroll(TerminalScroll::Lines(mut delta)) = command else {
        return command;
    };
    while let Ok(next) = commands.try_recv() {
        match next {
            ClientCommand::Scroll(TerminalScroll::Lines(next_delta)) => {
                delta = delta.saturating_add(next_delta);
            }
            other => {
                *carried = Some(other);
                break;
            }
        }
    }
    ClientCommand::Scroll(TerminalScroll::Lines(delta))
}

// Measure provisional wire payload without allocating a second serialized
// frame. Even a sparse decoded snapshot must fit the remaining aggregate cap.
fn provisional_frame_bytes(envelope: &ServerEnvelope, limit: usize) -> Option<usize> {
    struct Budget(usize);
    impl io::Write for Budget {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if bytes.len() > self.0 {
                return Err(io::Error::other(
                    "provisional source frame capacity exhausted",
                ));
            }
            self.0 -= bytes.len();
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let mut budget = Budget(limit);
    serde_json::to_writer(&mut budget, envelope).ok()?;
    Some(limit - budget.0)
}

fn serve_connection(
    context: &ConnectionContext<'_>,
    first_handshake: Option<DaemonHandshake>,
    carried: &mut Option<ClientCommand>,
    mut did_attach: impl FnMut(),
) -> ConnectionEnd {
    let ConnectionContext {
        socket,
        terminal_id,
        intent,
        commands,
        events,
        published,
        stop,
    } = context;
    let terminal_id = *terminal_id;
    published.clear_current_attachment();
    let connected_at = Instant::now();
    // Retire currentness on every EOF, retry, stop, or unwind before the next
    // connection can authenticate. The remembered proof remains unchanged.
    let _attachment = CurrentAttachment(published);
    if matches!(intent, ConnectionIntent::AuthorizedSpawn { .. }) {
        published
            .attachment
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .confirmed = false;
    }
    if stop.is_requested() {
        return ConnectionEnd::Stop;
    }
    let handshake_deadline = connected_at + DAEMON_READY_TIMEOUT;
    let (mut stream, ready) = match first_handshake {
        Some(DaemonHandshake {
            stream,
            proof,
            resumed,
        }) => (stream, Some((proof, resumed))),
        None => match connect_until(socket, handshake_deadline, || stop.is_requested()) {
            Ok(stream) => (stream, None),
            Err(_) if stop.is_requested() => return ConnectionEnd::Stop,
            Err(_) => return ConnectionEnd::Retry,
        },
    };
    let _connection = match stop.register_connection(&stream) {
        Ok(registration) => registration,
        Err(_) => return ConnectionEnd::Retry,
    };
    #[cfg(feature = "ui")]
    let health_request = ready.is_none().then(crate::daemon_health::begin);
    let connect_id = 1;
    // Keep partial frames across short polling timeouts.
    let mut handshake_codec = FrameCodec::new(MAX_FRAME_BYTES);
    let (proof, resumed) = if let Some(ready) = ready {
        ready
    } else {
        let connect = ClientEnvelope {
            version: PROTOCOL_VERSION,
            request_id: connect_id,
            proof: None,
            request: ClientRequest::Connect {
                expected_host: published.proof(),
                // Explicit callers must not confirm attachment before authentication.
                // Trusted GUI connections keep their original atomic resume path.
                resume: if matches!(intent, ConnectionIntent::AuthorizedSpawn { .. }) {
                    Vec::new()
                } else {
                    vec![ResumeCursor {
                        terminal_id,
                        generation: published.snapshot_cursor(),
                        event_sequence: published.event_sequence.load(Ordering::Acquire),
                    }]
                },
            },
        };
        if write_frame(
            &mut DeadlineWriter::new(&mut stream, handshake_deadline),
            &connect,
        )
        .is_err()
        {
            return ConnectionEnd::Retry;
        }

        loop {
            published.expire_retained(Instant::now());
            if stop.is_requested() {
                return ConnectionEnd::Stop;
            }
            if Instant::now() >= handshake_deadline {
                return ConnectionEnd::Retry;
            }
            let envelope = match handshake_codec.read::<ServerEnvelope>(
                &mut DeadlineReader::new(&mut stream, handshake_deadline)
                    .with_poll_interval(HANDSHAKE_POLL_INTERVAL),
            ) {
                Ok(Some(envelope)) => envelope,
                Ok(None) => return ConnectionEnd::Retry,
                Err(FrameError::Io(error)) if is_timeout(&error) => {
                    if carried.is_none() {
                        match commands.try_recv() {
                            Ok(ClientCommand::Stop) | Err(TryRecvError::Disconnected) => {
                                return ConnectionEnd::Stop;
                            }
                            Ok(command) => *carried = Some(command),
                            Err(TryRecvError::Empty) => {}
                        }
                    }
                    continue;
                }
                Err(error) => {
                    // The codec changed with the protocol version, so a frame from
                    // a daemon of another version is undecodable rather than merely
                    // unexpected. Without this the client retries forever against a
                    // mismatched daemon with nothing in the log to explain it.
                    tracing::warn!(
                        %error,
                        expected_version = PROTOCOL_VERSION,
                        "could not decode a daemon frame; the daemon may speak another protocol version"
                    );
                    return ConnectionEnd::Retry;
                }
            };
            // A capacity refusal can arrive before the daemon reads Connect.
            if envelope.version == PROTOCOL_VERSION
                && envelope.request_id.is_none()
                && let ServerMessage::Error(error) = envelope.message
            {
                return reject_handshake(events, published, stop, error);
            }
            let error = match validate_handshake(&envelope, PROTOCOL_VERSION, connect_id) {
                Ok(_) => None,
                Err(HandshakeError::InvalidReply(
                    ReplyError::IncompleteProof | ReplyError::ProofMismatch,
                )) => Some(ProtocolError::new(
                    ProtocolErrorCode::ProofMismatch,
                    "the daemon returned a different or incomplete session proof",
                    false,
                )),
                Err(HandshakeError::Remote(error)) => Some(error.clone()),
                Err(HandshakeError::InvalidReply(ReplyError::UnsupportedVersion { actual })) => {
                    #[cfg(feature = "ui")]
                    if let Some(health_request) = health_request {
                        crate::daemon_health::incompatible(socket, actual, health_request);
                    }
                    crate::diagnostics::record(crate::diagnostics::Event::ProtocolMismatch);
                    tracing::warn!(
                        actual,
                        expected = PROTOCOL_VERSION,
                        "the daemon speaks an unsupported protocol version"
                    );
                    return ConnectionEnd::Retry;
                }
                Err(
                    HandshakeError::InvalidReply(ReplyError::RequestIdMismatch { .. })
                    | HandshakeError::UnexpectedMessage(_),
                ) => {
                    return ConnectionEnd::Retry;
                }
            };
            if let Some(error) = error {
                return reject_handshake(events, published, stop, error);
            }
            match envelope.message {
                ServerMessage::Response {
                    response: ServerResponse::Connected { proof, resumed },
                } => break (proof, resumed),
                _ => unreachable!("validated Connect reply"),
            }
        }
    };
    if !published.pin_proof(&proof) {
        return reject_handshake(
            events,
            published,
            stop,
            ProtocolError::new(
                ProtocolErrorCode::ProofMismatch,
                "the daemon returned a different or incomplete session proof",
                false,
            ),
        );
    }
    if matches!(intent, ConnectionIntent::AuthorizedSpawn { .. }) && !resumed.is_empty() {
        return reject_handshake(
            events,
            published,
            stop,
            ProtocolError::new(
                ProtocolErrorCode::InvalidRequest,
                "Daemon resumed an explicit caller before authentication",
                false,
            ),
        );
    }
    let mut attached = false;
    if let Some(terminal) = resumed
        .iter()
        .find(|terminal| terminal.session.id == terminal_id && terminal.attached)
    {
        if matches!(intent, ConnectionIntent::Observe) {
            published
                .event_sequence
                .fetch_max(terminal.event_sequence, Ordering::AcqRel);
        }
        published.observe_activity(terminal.activity);
        if published
            .observe_agent_activity(events, terminal.agent_activity)
            .is_err()
        {
            return ConnectionEnd::Retry;
        }
        published.confirm_attachment(&proof);
        did_attach();
        attached = true;
    }

    #[cfg(feature = "ui")]
    if let Some(health_request) = health_request {
        crate::daemon_health::frame(&stream, None, health_request);
    }

    let mut next_request_id = connect_id + 1;
    let mut authorized_existing = false;
    if let ConnectionIntent::AuthorizedSpawn { spawn, authority } = intent {
        // Keep all queued commands untouched until both replies are authenticated,
        // correlated, and pinned to this connection's exact host proof.
        let mut exchange = |request| -> Result<ServerResponse, ConnectionEnd> {
            let request_id = next_request_id;
            next_request_id += 1;
            if write_frame(
                &mut DeadlineWriter::new(&mut stream, handshake_deadline),
                &ClientEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id,
                    proof: Some(proof.clone()),
                    request,
                },
            )
            .is_err()
            {
                return Err(ConnectionEnd::Retry);
            }
            loop {
                if stop.is_requested() {
                    return Err(ConnectionEnd::Stop);
                }
                if Instant::now() >= handshake_deadline {
                    return Err(ConnectionEnd::Retry);
                }
                let envelope = match handshake_codec.read::<ServerEnvelope>(
                    &mut DeadlineReader::new(&mut stream, handshake_deadline)
                        .with_poll_interval(HANDSHAKE_POLL_INTERVAL),
                ) {
                    Ok(Some(envelope)) => envelope,
                    Ok(None) => return Err(ConnectionEnd::Retry),
                    Err(FrameError::Io(error)) if is_timeout(&error) => continue,
                    Err(_) => return Err(ConnectionEnd::Retry),
                };
                if envelope.version != PROTOCOL_VERSION || envelope.proof != proof {
                    return Err(reject_handshake(
                        events,
                        published,
                        stop,
                        ProtocolError::new(
                            ProtocolErrorCode::ProofMismatch,
                            "Daemon authentication reply changed protocol or host proof",
                            false,
                        ),
                    ));
                }
                if envelope.request_id != Some(request_id) {
                    return Err(reject_handshake(
                        events,
                        published,
                        stop,
                        ProtocolError::new(
                            ProtocolErrorCode::InvalidRequest,
                            "Daemon authentication reply was not correlated",
                            false,
                        ),
                    ));
                }
                match envelope.message {
                    ServerMessage::Response { response } => return Ok(response),
                    ServerMessage::Error(error) => {
                        return Err(reject_handshake(events, published, stop, error));
                    }
                    _ => {
                        return Err(reject_handshake(
                            events,
                            published,
                            stop,
                            ProtocolError::new(
                                ProtocolErrorCode::InvalidRequest,
                                "Unexpected daemon authentication message",
                                false,
                            ),
                        ));
                    }
                }
            }
        };
        match exchange(ClientRequest::Authenticate {
            authority: authority.clone(),
        }) {
            Ok(ServerResponse::Accepted) => {}
            Err(end) => return end,
            _ => {
                return reject_handshake(
                    events,
                    published,
                    stop,
                    ProtocolError::new(
                        ProtocolErrorCode::InvalidRequest,
                        "Daemon did not accept caller authentication",
                        false,
                    ),
                );
            }
        }
        // Pages arrive in identity order, so the listing stops at the page
        // that reaches this terminal's identity.
        let mut after = None;
        let existing = loop {
            let (terminals, complete) = match exchange(ClientRequest::ListPage { after }) {
                Ok(ServerResponse::ListedPage {
                    terminals,
                    complete,
                }) if super::ipc::page_follows(after, &terminals, complete) => {
                    (terminals, complete)
                }
                Err(end) => return end,
                _ => {
                    return reject_handshake(
                        events,
                        published,
                        stop,
                        ProtocolError::new(
                            ProtocolErrorCode::InvalidRequest,
                            "Daemon did not return authenticated terminal inventory",
                            false,
                        ),
                    );
                }
            };
            let last = terminals.last().map(|terminal| terminal.session.id);
            if let Some(terminal) = terminals
                .into_iter()
                .find(|terminal| terminal.session.id == terminal_id)
            {
                break Some(terminal);
            }
            if complete || last.is_some_and(|last| last > terminal_id) {
                break None;
            }
            after = last;
        };
        if let Some(terminal) = existing {
            if !spawn.matches_source(&terminal.session) {
                return reject_handshake(
                    events,
                    published,
                    stop,
                    ProtocolError::new(
                        ProtocolErrorCode::InvalidRequest,
                        "Existing terminal has a different original source",
                        false,
                    ),
                );
            }
            authorized_existing = true;
        }
    }

    if crate::descriptor::set_write_timeout_or_hangup(&stream, Some(DAEMON_READY_TIMEOUT)).is_err()
    {
        return ConnectionEnd::Retry;
    }
    let mut connection = match ConnectionIo::new(stream, terminal_id) {
        Ok(connection) => connection,
        Err(_) => return ConnectionEnd::Retry,
    };
    // This inner guard is dropped before ConnectionIo, whose destructor joins
    // its reader. EOF/retry must retire currentness before that join can wait.
    let _connected_attachment = CurrentAttachment(published);

    let mut pending = BTreeMap::new();
    let mut snapshot_pending = false;
    let mut last_acknowledgement = 0;

    if stop.is_requested() {
        published.clear_current_attachment();
        connection.close();
        return ConnectionEnd::Stop;
    }

    if !attached {
        let (kind, request) = match intent {
            ConnectionIntent::AuthorizedSpawn { .. } if authorized_existing => (
                PendingRequest::Attach,
                ClientRequest::Attach {
                    terminal_id,
                    after_generation: published.snapshot_cursor(),
                    after_event_sequence: published.event_sequence.load(Ordering::Acquire),
                },
            ),
            ConnectionIntent::Attach | ConnectionIntent::Observe => (
                PendingRequest::Attach,
                ClientRequest::Attach {
                    terminal_id,
                    after_generation: published.snapshot_cursor(),
                    after_event_sequence: published.event_sequence.load(Ordering::Acquire),
                },
            ),
            ConnectionIntent::Spawn(spawn) | ConnectionIntent::AuthorizedSpawn { spawn, .. } => {
                let mut options = spawn.options.clone();
                options.initially_visible = published.is_visible();
                (
                    PendingRequest::Spawn,
                    ClientRequest::Spawn {
                        session: spawn.session.clone(),
                        options,
                    },
                )
            }
        };
        if send_request(
            connection.writer(),
            &proof,
            &mut next_request_id,
            &mut pending,
            kind,
            request,
        )
        .is_err()
        {
            return ConnectionEnd::Retry;
        }
    }

    if stop.is_requested() {
        published.clear_current_attachment();
        connection.close();
        return ConnectionEnd::Stop;
    }

    // Explicit callers must validate the actual Attach/Spawn descriptor before
    // restoring presentation or acknowledging a former output scope. Trusted
    // GUI callers retain their existing pre-reply restoration order.
    let mut presentation_restore_pending = true;
    let mut provisional_frames = VecDeque::new();
    let mut provisional_bytes = 0_usize;
    loop {
        // Exact attachment wakes its waiter, which may immediately stop this
        // explicit caller. Do not restore presentation after that stop.
        if presentation_restore_pending
            && matches!(intent, ConnectionIntent::AuthorizedSpawn { .. })
            && stop.is_requested()
        {
            published.clear_current_attachment();
            connection.close();
            return ConnectionEnd::Stop;
        }
        if presentation_restore_pending
            && (!matches!(intent, ConnectionIntent::AuthorizedSpawn { .. }) || attached)
        {
            if send_request(
                connection.writer(),
                &proof,
                &mut next_request_id,
                &mut pending,
                PendingRequest::Command("restore hosted terminal visibility"),
                ClientRequest::SetVisibility {
                    terminal_id,
                    visibility: published.desired_visibility(),
                },
            )
            .is_err()
            {
                return ConnectionEnd::Retry;
            }
            if let Some(request) = restored_output_observation(published, terminal_id)
                && send_request(
                    connection.writer(),
                    &proof,
                    &mut next_request_id,
                    &mut pending,
                    PendingRequest::Command("restore terminal output observation"),
                    request,
                )
                .is_err()
            {
                return ConnectionEnd::Retry;
            }

            presentation_restore_pending = false;
        }
        published.expire_retained(Instant::now());
        if stop.is_requested() {
            published.clear_current_attachment();
            connection.close();
            return ConnectionEnd::Stop;
        }
        while pending.len() < MAX_IN_FLIGHT_REQUESTS && provisional_frames.is_empty() {
            // An explicit caller also waits for the exact source reply before
            // consuming queued input: inventory may change before Attach.
            if matches!(intent, ConnectionIntent::AuthorizedSpawn { .. }) && !attached {
                break;
            }
            if stop.is_requested() {
                published.clear_current_attachment();
                connection.close();
                return ConnectionEnd::Stop;
            }
            let command = if let Some(command) = carried.take() {
                Ok(command)
            } else {
                commands.try_recv()
            };
            let mut command = match command {
                Ok(command) => command,
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => ClientCommand::Stop,
            };
            command = coalesce_client_scroll_command(command, commands, carried);
            if stop.is_requested() {
                published.clear_current_attachment();
                connection.close();
                return ConnectionEnd::Stop;
            }
            if matches!(command, ClientCommand::Stop) {
                published.clear_current_attachment();
                connection.close();
                return ConnectionEnd::Stop;
            }
            if !command.belongs_to_connection(connected_at) {
                continue;
            }
            let operation = command.operation();
            let pending_kind = match &command {
                ClientCommand::Input(_)
                | ClientCommand::Paste(..)
                | ClientCommand::Key(_)
                | ClientCommand::Mouse(_) => PendingRequest::Input(operation),
                ClientCommand::AcknowledgeConversation(_) => PendingRequest::ConversationRead,
                ClientCommand::Hibernate => PendingRequest::Hibernate,
                ClientCommand::ShutdownTerminal(completed) => {
                    PendingRequest::Shutdown(completed.clone())
                }
                _ => PendingRequest::Command(operation),
            };
            if send_request(
                connection.writer(),
                &proof,
                &mut next_request_id,
                &mut pending,
                pending_kind,
                command.into_request(terminal_id),
            )
            .is_err()
            {
                return ConnectionEnd::Retry;
            }
        }

        if attached && pending.len() < MAX_IN_FLIGHT_REQUESTS {
            let acknowledged = published.acknowledged_generation.load(Ordering::Acquire);
            if acknowledged > last_acknowledgement {
                if send_request(
                    connection.writer(),
                    &proof,
                    &mut next_request_id,
                    &mut pending,
                    PendingRequest::Acknowledge,
                    ClientRequest::AcknowledgeRedraw {
                        terminal_id,
                        generation: acknowledged,
                    },
                )
                .is_err()
                {
                    return ConnectionEnd::Retry;
                }
                last_acknowledgement = acknowledged;
            }
        }

        let work = if attached && !provisional_frames.is_empty() {
            ClientWork::Server(provisional_frames.pop_front().unwrap())
        } else if pending.len() < MAX_IN_FLIGHT_REQUESTS
            && !(matches!(intent, ConnectionIntent::AuthorizedSpawn { .. }) && !attached)
        {
            wait_for_client_work(stop, commands, connection.incoming(), published)
        } else {
            wait_for_server_or_stop(stop, connection.incoming(), published)
        };
        let envelope = match work {
            ClientWork::Acknowledge | ClientWork::RetainedExpired => continue,
            ClientWork::Stop => {
                published.clear_current_attachment();
                connection.close();
                return ConnectionEnd::Stop;
            }
            ClientWork::Command(command) => {
                *carried = Some(command);
                continue;
            }
            ClientWork::Server(envelope) => envelope,
            ClientWork::CommandsClosed => {
                published.clear_current_attachment();
                connection.close();
                return ConnectionEnd::Stop;
            }
            ClientWork::ServerClosed => return ConnectionEnd::Retry,
        };
        if envelope.version != PROTOCOL_VERSION {
            #[cfg(feature = "ui")]
            crate::daemon_health::incompatible(
                socket,
                envelope.version,
                crate::daemon_health::begin(),
            );
            return ConnectionEnd::Retry;
        }
        if envelope.proof != proof {
            return ConnectionEnd::Retry;
        }
        if matches!(
            intent,
            ConnectionIntent::AuthorizedSpawn { .. } | ConnectionIntent::Observe
        ) && !attached
            && envelope.request_id.is_none()
            && matches!(
                &envelope.message,
                ServerMessage::TerminalObserved { terminal_id: id, .. }
                    | ServerMessage::TerminalWorker { terminal_id: id, .. }
                    | ServerMessage::Redraw { terminal_id: id, .. }
                    | ServerMessage::Snapshot { terminal_id: id, .. }
                    | ServerMessage::Event { terminal_id: id, .. }
                    | ServerMessage::Synchronized { terminal_id: id, .. }
                    if *id == terminal_id
            )
        {
            // Host subscriptions are installed before their response is queued,
            // so broadcasts can precede the source descriptor. Hold them
            // without publication, requests or cursor advancement until it
            // has established the source and the observer's live event cursor.
            let encoded_bytes = provisional_frame_bytes(
                &envelope,
                MAX_FRAME_BYTES.saturating_sub(provisional_bytes),
            );
            if provisional_frames.len() == EVENT_CAPACITY || encoded_bytes.is_none() {
                // The old replay cursor is unchanged. Reconnect can ask the
                // authenticated original for its replay instead of dropping data.
                return ConnectionEnd::Retry;
            }
            provisional_bytes += encoded_bytes.unwrap();
            provisional_frames.push_back(envelope);
            continue;
        }

        match envelope.message {
            ServerMessage::TerminalWorker {
                terminal_id: id,
                instance,
            } if envelope.request_id.is_none() && id == terminal_id => {
                if !published.observe_worker(instance) {
                    return reject_handshake(
                        events,
                        published,
                        stop,
                        ProtocolError::new(
                            ProtocolErrorCode::ProofMismatch,
                            "The attached terminal worker changed",
                            false,
                        ),
                    );
                }
            }
            ServerMessage::Response { response } => {
                let Some(request_id) = envelope.request_id else {
                    return ConnectionEnd::Retry;
                };
                let Some(kind) = pending.remove(&request_id) else {
                    return ConnectionEnd::Retry;
                };
                // Diagnostic correlation only; IDs are scoped to this connection.
                if matches!(&kind, PendingRequest::Input("paste into terminal")) {
                    tracing::debug!(target: "cagents::terminal_input", %terminal_id, request_id,
                    stage = "rpc_result", outcome = if matches!(&response, ServerResponse::Accepted) {
                        "accepted"
                    } else {
                        "unexpected_response"
                    });
                }
                match (kind, response) {
                    (PendingRequest::Attach, ServerResponse::Attached { terminal })
                        if terminal.session.id == terminal_id =>
                    {
                        if let ConnectionIntent::AuthorizedSpawn { spawn, .. } = intent
                            && !spawn.matches_source(&terminal.session)
                        {
                            return reject_handshake(
                                events,
                                published,
                                stop,
                                ProtocolError::new(
                                    ProtocolErrorCode::InvalidRequest,
                                    "Attached terminal has a different original source",
                                    false,
                                ),
                            );
                        }
                        attached = true;
                        if matches!(intent, ConnectionIntent::Observe) {
                            published
                                .event_sequence
                                .fetch_max(terminal.event_sequence, Ordering::AcqRel);
                        }
                        published.observe_activity(terminal.activity);
                        if published
                            .observe_agent_activity(events, terminal.agent_activity)
                            .is_err()
                        {
                            return ConnectionEnd::Retry;
                        }
                        if events
                            .try_send(TerminalEvent::ResumeHintChanged(
                                terminal.session.resume_hint,
                            ))
                            .is_err()
                        {
                            return ConnectionEnd::Retry;
                        }
                        published.request_semantic_wake();
                        published.confirm_attachment(&proof);
                        did_attach();
                    }
                    (PendingRequest::Spawn, ServerResponse::Spawned { terminal })
                        if terminal.session.id == terminal_id =>
                    {
                        if let ConnectionIntent::AuthorizedSpawn { spawn, .. } = intent
                            && !spawn.matches_source(&terminal.session)
                        {
                            return reject_handshake(
                                events,
                                published,
                                stop,
                                ProtocolError::new(
                                    ProtocolErrorCode::InvalidRequest,
                                    "Attached terminal has a different original source",
                                    false,
                                ),
                            );
                        }
                        attached = true;
                        published.observe_activity(terminal.activity);
                        if published
                            .observe_agent_activity(events, terminal.agent_activity)
                            .is_err()
                        {
                            return ConnectionEnd::Retry;
                        }
                        if events
                            .try_send(TerminalEvent::ResumeHintChanged(
                                terminal.session.resume_hint,
                            ))
                            .is_err()
                        {
                            return ConnectionEnd::Retry;
                        }
                        published.request_semantic_wake();
                        published.confirm_attachment(&proof);
                        did_attach();
                    }
                    (
                        PendingRequest::Snapshot,
                        ServerResponse::Snapshot {
                            terminal_id: response_id,
                            snapshot,
                        },
                    ) if response_id == terminal_id => {
                        snapshot_pending = false;
                        if let Some(snapshot) = snapshot
                            && !published.apply(snapshot)
                        {
                            // The delta base is gone. Re-ask from scratch;
                            // `after_generation: 0` always yields a full grid.
                            if send_request(
                                connection.writer(),
                                &proof,
                                &mut next_request_id,
                                &mut pending,
                                PendingRequest::Snapshot,
                                ClientRequest::Snapshot {
                                    terminal_id,
                                    after_generation: 0,
                                },
                            )
                            .is_err()
                            {
                                return ConnectionEnd::Retry;
                            }
                            snapshot_pending = true;
                        }
                    }
                    (PendingRequest::ConversationRead, ServerResponse::Accepted)
                    | (PendingRequest::Acknowledge, ServerResponse::Accepted)
                    | (PendingRequest::Command(_), ServerResponse::Accepted)
                    | (PendingRequest::Input(_), ServerResponse::Accepted) => {}
                    (PendingRequest::Hibernate, ServerResponse::Accepted) => {}
                    (PendingRequest::Shutdown(completed), ServerResponse::Accepted) => {
                        let _ = completed.try_send(());
                    }
                    (
                        PendingRequest::Command(operation) | PendingRequest::Input(operation),
                        unexpected,
                    ) => {
                        publish_event(
                            events,
                            published,
                            TerminalEvent::Error {
                                operation,
                                message: format!(
                                    "unexpected cagents daemon response: {unexpected:?}"
                                ),
                            },
                        );
                    }
                    _ => return ConnectionEnd::Retry,
                }
            }
            ServerMessage::Error(error) => {
                // Keep refusal diagnostics behind the same version/proof fence
                // and an existing pending request, without retaining paste data.
                if let Some(request_id) = envelope.request_id
                    && matches!(
                        pending.get(&request_id),
                        Some(PendingRequest::Input("paste into terminal"))
                    )
                {
                    tracing::debug!(target: "cagents::terminal_input", %terminal_id, request_id,
                    stage = "rpc_result", outcome = if error.code == ProtocolErrorCode::QueueFull {
                        "queue_full"
                    } else {
                        "refused"
                    });
                }
                if is_committed_daemon_shutdown(&error) {
                    // In-flight controls can reach the old daemon after its
                    // checkpoint commits. Keep the runtime alive until the
                    // reconnect handshake observes the replacement proof and
                    // hands off to the UI's ownership-checked recovery.
                    return ConnectionEnd::Retry;
                }
                let Some(request_id) = envelope.request_id else {
                    // The daemon severed this connection on its own — it fell
                    // behind its delivery queue, or the daemon is at capacity.
                    // The frame carries the only accurate reason the UI can
                    // report; without it a drop looks like a dead daemon.
                    let retryable = error.retryable;
                    if !retryable {
                        published.fail_attachment(error.message.clone());
                    }
                    publish_protocol_error(events, published, "cagents daemon connection", error);
                    return if retryable {
                        ConnectionEnd::Retry
                    } else {
                        ConnectionEnd::Stop
                    };
                };
                let request = pending.remove(&request_id);
                // An older compatible daemon only recognizes this request on
                // native chat. Refusal of the optional attention operation
                // does not indicate a broken PTY attachment.
                if matches!(request, Some(PendingRequest::ConversationRead))
                    && error.code != ProtocolErrorCode::ProofMismatch
                {
                    tracing::debug!(%terminal_id, message = %error.message, "terminal conversation read was refused");
                    continue;
                }
                if let Some(PendingRequest::Input(operation)) = &request {
                    let refusal = match (error.code, error.retryable, error.message.as_str()) {
                        (ProtocolErrorCode::QueueFull, true, _) => {
                            Some(InputRejectionReason::QueueFull)
                        }
                        // These exact host admission errors precede any input
                        // effect. Completion can race its response; keep the
                        // attachment to receive the actual Completed event.
                        (
                            ProtocolErrorCode::TerminalUnavailable,
                            true,
                            "the terminal worker has closed",
                        )
                        | (
                            ProtocolErrorCode::TerminalUnavailable,
                            false,
                            "terminal output has completed",
                        ) => Some(InputRejectionReason::WorkerClosed),
                        _ => None,
                    };
                    if let Some(reason) = refusal {
                        // Version, proof and exact request correlation have
                        // passed. Never replay this refused command.
                        published.reject_input(events, operation, reason);
                        continue;
                    }
                }
                let mut attachment_failed = false;
                let operation = match request {
                    Some(PendingRequest::Attach) => {
                        attachment_failed = true;
                        published.mark_detached();
                        "attach hosted terminal"
                    }
                    Some(PendingRequest::Spawn) => {
                        attachment_failed = true;
                        published.mark_detached();
                        "spawn hosted terminal"
                    }
                    Some(PendingRequest::Snapshot) => {
                        snapshot_pending = false;
                        "fetch hosted terminal snapshot"
                    }
                    Some(PendingRequest::Acknowledge) => "acknowledge hosted terminal redraw",
                    Some(PendingRequest::ConversationRead) => "acknowledge conversation attention",
                    Some(PendingRequest::Hibernate) => "hibernate terminal",
                    Some(PendingRequest::Shutdown(_)) => "shutdown terminal",
                    Some(PendingRequest::Command(operation) | PendingRequest::Input(operation)) => {
                        operation
                    }
                    None => return ConnectionEnd::Retry,
                };
                let retry = error.retryable && error.code != ProtocolErrorCode::ProofMismatch;
                let fatal =
                    !retry && (attachment_failed || error.code == ProtocolErrorCode::ProofMismatch);
                if fatal {
                    published.fail_attachment(format!("{operation}: {}", error.message));
                }
                publish_protocol_error(events, published, operation, error);
                if fatal {
                    return ConnectionEnd::Stop;
                }
                if retry {
                    return ConnectionEnd::Retry;
                }
            }
            ServerMessage::TerminalObserved {
                terminal_id: observed_id,
                epoch,
            } if envelope.request_id.is_none() && observed_id == terminal_id => {
                published.observe_output(epoch);
            }
            ServerMessage::Redraw {
                terminal_id: redraw_id,
                generation,
            } if envelope.request_id.is_none() && redraw_id == terminal_id => {
                if published.needs_snapshot(generation, snapshot_pending) {
                    if send_request(
                        connection.writer(),
                        &proof,
                        &mut next_request_id,
                        &mut pending,
                        PendingRequest::Snapshot,
                        ClientRequest::Snapshot {
                            terminal_id,
                            after_generation: published.snapshot_cursor(),
                        },
                    )
                    .is_err()
                    {
                        return ConnectionEnd::Retry;
                    }
                    snapshot_pending = true;
                }
            }
            ServerMessage::Snapshot {
                terminal_id: snapshot_id,
                snapshot,
            } if envelope.request_id.is_none() && snapshot_id == terminal_id => {
                if !published.apply(snapshot) && !snapshot_pending {
                    if send_request(
                        connection.writer(),
                        &proof,
                        &mut next_request_id,
                        &mut pending,
                        PendingRequest::Snapshot,
                        ClientRequest::Snapshot {
                            terminal_id,
                            after_generation: 0,
                        },
                    )
                    .is_err()
                    {
                        return ConnectionEnd::Retry;
                    }
                    snapshot_pending = true;
                }
            }
            ServerMessage::Event {
                terminal_id: event_id,
                sequence,
                event,
            } if envelope.request_id.is_none() && event_id == terminal_id => {
                match accept_server_event(events, published, sequence, event.into()) {
                    Ok(()) => {}
                    Err(TrySendError::Full(_)) => return ConnectionEnd::Retry,
                    Err(TrySendError::Disconnected(_)) => return ConnectionEnd::Stop,
                }
            }
            ServerMessage::Synchronized {
                terminal_id: synchronized_id,
                generation,
                event_sequence,
            } if envelope.request_id.is_none() && synchronized_id == terminal_id => {
                published
                    .event_sequence
                    .fetch_max(event_sequence, Ordering::AcqRel);
                if published.needs_snapshot(generation, snapshot_pending) {
                    if send_request(
                        connection.writer(),
                        &proof,
                        &mut next_request_id,
                        &mut pending,
                        PendingRequest::Snapshot,
                        ClientRequest::Snapshot {
                            terminal_id,
                            after_generation: published.snapshot_cursor(),
                        },
                    )
                    .is_err()
                    {
                        return ConnectionEnd::Retry;
                    }
                    snapshot_pending = true;
                }
            }
            ServerMessage::HostShuttingDown if envelope.request_id.is_none() => {
                return ConnectionEnd::Retry;
            }
            _ => return ConnectionEnd::Retry,
        }
    }
}

fn send_request(
    (stream, codec): (&mut UnixStream, &mut FrameCodec),
    proof: &HostSessionProof,
    next_request_id: &mut u64,
    pending: &mut BTreeMap<u64, PendingRequest>,
    kind: PendingRequest,
    request: ClientRequest,
) -> Result<(), FrameError> {
    let request_id = *next_request_id;
    *next_request_id = (*next_request_id).wrapping_add(1).max(2);
    let paste = match &request {
        ClientRequest::Paste {
            terminal_id,
            text,
            origin,
        } => Some((
            *terminal_id,
            text.len(),
            match origin {
                PasteOrigin::Clipboard => "clipboard",
                PasteOrigin::Drop => "drop",
            },
        )),
        _ => None,
    };
    if let Some((terminal_id, bytes, origin)) = paste {
        tracing::debug!(target: "cagents::terminal_input", %terminal_id, request_id,
            stage = "rpc_write", origin, bytes, outcome = "started");
    }
    let result = codec.write(
        stream,
        &ClientEnvelope {
            version: PROTOCOL_VERSION,
            request_id,
            proof: Some(proof.clone()),
            request,
        },
    );
    if let Some((terminal_id, bytes, origin)) = paste {
        tracing::debug!(target: "cagents::terminal_input", %terminal_id, request_id,
            stage = "rpc_write", origin, bytes, outcome = if result.is_ok() { "written" } else { "failed" });
    }
    result?;
    pending.insert(request_id, kind);
    Ok(())
}

fn is_timeout(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted
    )
}

fn accept_server_event(
    events: &Sender<TerminalEvent>,
    published: &HostedPublishedState,
    sequence: u64,
    event: TerminalEvent,
) -> Result<(), TrySendError<TerminalEvent>> {
    if sequence <= published.event_sequence.load(Ordering::Acquire) {
        return Ok(());
    }
    match event {
        TerminalEvent::AgentActivityChanged(activity) => {
            published.observe_agent_activity(events, activity)?;
        }
        event => {
            // Recovery metadata can change without an activity transition.
            // The daemon independently emits identity/activity clears. Clearing
            // here would lose a stable Working state until its next change,
            // since clients no longer poll to repair it.
            if matches!(
                event,
                TerminalEvent::Exited { .. }
                    | TerminalEvent::Completed { .. }
                    | TerminalEvent::Error { .. }
            ) {
                published.observe_agent_activity(events, None)?;
            }
            events.try_send(event)?;
        }
    }
    published.event_sequence.store(sequence, Ordering::Release);
    published.request_semantic_wake();
    Ok(())
}

fn is_committed_daemon_shutdown(error: &ProtocolError) -> bool {
    // Installed daemons report this with retryable=false: that incarnation
    // will never accept controls again. It is nevertheless transient for the
    // UI. Match only this specific refusal, not other unavailable terminals,
    // and retain compatibility without changing the wire protocol mid-upgrade.
    error.code == ProtocolErrorCode::TerminalUnavailable
        && error.message
            == "Daemon upgrade/shutdown is committed; no further control mutations are accepted"
}

fn reject_handshake(
    events: &Sender<TerminalEvent>,
    published: &HostedPublishedState,
    stop: &WorkerStop,
    error: ProtocolError,
) -> ConnectionEnd {
    if is_committed_daemon_shutdown(&error) {
        return ConnectionEnd::Retry;
    }
    // A reconnect can recover transport failures, but this handle may never
    // target another incarnation, even when the protocol marks it retryable.
    let retry = error.retryable && error.code != ProtocolErrorCode::ProofMismatch;
    if retry {
        publish_protocol_error(events, published, "connect to cagents daemon", error);
        return ConnectionEnd::Retry;
    }

    published.fail_attachment(error.message.clone());
    // The terminal cannot recover after this worker exits. Preserve its final
    // failure even when earlier events fill the inbox, but let dropping the
    // handle cancel the wait. Wake the consumer before applying backpressure.
    published.request_semantic_wake();
    if stop.is_requested() {
        return ConnectionEnd::Stop;
    }
    let event = TerminalEvent::Error {
        operation: "connect to cagents daemon",
        message: error.message,
    };
    crossbeam_channel::select_biased! {
        recv(stop.notification()) -> _ => {}
        send(events, event) -> sent => {
            if sent.is_ok() {
                published.request_semantic_wake();
            }
        }
    }
    ConnectionEnd::Stop
}

fn publish_protocol_error(
    events: &Sender<TerminalEvent>,
    published: &HostedPublishedState,
    operation: &'static str,
    error: ProtocolError,
) {
    publish_event(
        events,
        published,
        TerminalEvent::Error {
            operation,
            message: error.message,
        },
    );
}

fn publish_event(
    events: &Sender<TerminalEvent>,
    published: &HostedPublishedState,
    event: TerminalEvent,
) {
    if events.try_send(event).is_ok() {
        published.request_semantic_wake();
    }
}

/// The real client publication state, retained across host-handler test steps.
#[cfg(all(any(test, feature = "test-support"), feature = "host"))]
pub struct RetainedPresentationFixture(HostedPublishedState);

#[cfg(all(any(test, feature = "test-support"), feature = "host"))]
impl RetainedPresentationFixture {
    #[allow(
        clippy::new_without_default,
        reason = "a test fixture, constructed only explicitly"
    )]
    pub fn new() -> Self {
        Self(HostedPublishedState::new(None, true, Arc::new(|_| {})))
    }

    pub fn set_visibility(&self, visibility: TerminalVisibility) {
        if visibility == TerminalVisibility::Hibernated {
            self.0.hibernate();
        } else {
            self.0.set_visibility(visibility);
        }
    }

    pub fn cursor(&self) -> u64 {
        self.0.snapshot_cursor()
    }

    pub fn needs_snapshot(&self, generation: u64) -> bool {
        self.0.needs_snapshot(generation, false)
    }

    pub fn apply(&self, snapshot: TerminalSnapshot) -> bool {
        self.0.apply(snapshot)
    }

    pub fn frame(&self) -> Arc<RenderSnapshot> {
        self.0.frame()
    }
}

fn restored_output_observation(
    published: &HostedPublishedState,
    terminal_id: TerminalId,
) -> Option<ClientRequest> {
    let epoch = published
        .output_observation
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .epoch;
    (epoch != 0).then_some(ClientRequest::TerminalAcknowledge { terminal_id, epoch })
}

#[cfg(test)]
mod tests {
    mod explicit_authority_tests;
    mod input_rejection_tests;

    mod reconnect_publication {
        use super::*;

        fn reveal(visibility: TerminalVisibility) {
            let published = HostedPublishedState::new(None, true, Arc::new(|_| {}));
            let grid = |generation| RenderSnapshot {
                generation,
                columns: 1,
                rows: 1,
                ..RenderSnapshot::empty()
            };
            assert!(published.apply(TerminalSnapshot::full(&grid(100))));
            if visibility == TerminalVisibility::Hibernated {
                published.hibernate();
            } else {
                published.set_visibility(visibility);
            }
            assert_eq!(published.snapshot_cursor(), SUPPRESS_GRID_REPLAY);
            assert!(!published.needs_snapshot(101, false));
            published.set_visible(true);
            assert!(published.needs_snapshot(101, false));
            assert!(!published.needs_snapshot(101, true));
            assert!(published.apply(TerminalSnapshot::full(&grid(99))));
            assert_eq!(published.frame().generation, 100);
            for generation in [101, 102, 103] {
                assert!(published.needs_snapshot(generation, false));
                assert!(published.apply(TerminalSnapshot::full(&grid(generation))));
                assert_eq!(published.frame().generation, generation);
                assert!(!published.needs_snapshot(generation, false));
            }
        }

        #[test]
        fn a_hidden_reconnect_only_rearms_output_until_an_explicit_conversation_read() {
            let published = HostedPublishedState::new(None, true, Arc::new(|_| {}));
            published.set_visibility(TerminalVisibility::Hidden);
            published.output_observation.lock().unwrap().epoch = 8;
            let id = TerminalId::new();
            assert_eq!(
                restored_output_observation(&published, id),
                Some(ClientRequest::TerminalAcknowledge {
                    terminal_id: id,
                    epoch: 8
                }),
            );
            let connected_at = Instant::now();
            let previous =
                ClientCommand::AcknowledgeConversation(connected_at - Duration::from_millis(1));
            let current = ClientCommand::AcknowledgeConversation(connected_at);
            assert!(!previous.belongs_to_connection(connected_at));
            assert!(current.belongs_to_connection(connected_at));
            assert_eq!(
                current.into_request(id),
                ClientRequest::ChatAcknowledge {
                    chat_id: id,
                    epoch: 1
                },
            );
        }

        #[test]
        fn hidden_reveal_preserves_the_finite_publication_watermark() {
            reveal(TerminalVisibility::Hidden);
        }

        #[test]
        fn hibernated_reveal_preserves_the_finite_publication_watermark() {
            reveal(TerminalVisibility::Hibernated);
        }
    }

    use std::{os::unix::net::UnixListener, sync::atomic::AtomicUsize};

    use crate::{
        model::{BootId, HostIncarnation, HostSessionId, LaunchRecipe},
        terminal::ipc::{TerminalDescriptor, read_frame},
    };

    use super::*;
    #[test]
    fn attachment_worker_receipt_cannot_change_on_an_existing_surface() {
        let state = HostedPublishedState::new(None, true, Arc::new(|_| {}));
        let original = uuid::Uuid::new_v4();
        assert!(!state.observe_worker(uuid::Uuid::nil()));
        assert!(state.observe_worker(original));
        assert!(state.observe_worker(original));
        state.mark_detached();
        assert!(!state.observe_worker(uuid::Uuid::new_v4()));
        assert_eq!(*state.execution_instance.lock().unwrap(), Some(original));
    }
    #[test]
    fn stopping_an_attachment_interrupts_blocked_socket_io() {
        let stop = Arc::new(WorkerStop::default());
        let (mut client, _server) = UnixStream::pair().unwrap();
        let registration = stop.register_connection(&client).unwrap();
        let (started_tx, started_rx) = crossbeam_channel::bounded(1);
        let (finished_tx, finished_rx) = crossbeam_channel::bounded(1);
        let worker = thread::spawn(move || {
            use std::io::Write;
            started_tx.send(()).unwrap();
            let result = client.write_all(&vec![0; 4 * 1024 * 1024]);
            finished_tx.send(result.is_err()).unwrap();
        });
        started_rx.recv().unwrap();
        stop.request();
        assert!(finished_rx.recv_timeout(Duration::from_secs(1)).unwrap());
        worker.join().unwrap();
        drop(registration);
        assert!(stop.connection.lock().unwrap().is_none());
        let (client, _server) = UnixStream::pair().unwrap();
        let _registration = stop.register_connection(&client).unwrap();
        assert!(client.take_error().unwrap().is_none());
        use std::io::Read;
        assert_eq!((&client).read(&mut [0]).unwrap(), 0);
    }
    #[test]
    fn startup_waits_for_six_second_restoration_before_accepting_listener() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("daemon.sock");
        let timeout = Duration::from_secs(35);
        assert!(
            daemon_startup_ready(&socket, timeout, Duration::from_secs(6), None)
                .unwrap()
                .is_none()
        );
        let _listener = crate::descriptor::bind(&socket).unwrap();
        assert!(
            daemon_startup_ready(&socket, timeout, Duration::from_secs(6), None)
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn startup_backlog_pressure_uses_the_remaining_readiness_budget() {
        use std::os::fd::AsRawFd;

        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("daemon.sock");
        let listener = crate::descriptor::bind(&socket).unwrap();
        // SAFETY: the fixture owns this listening descriptor.
        assert_eq!(
            unsafe { libc::listen(listener.as_raw_fd(), crate::descriptor::ONE_PENDING_BACKLOG) },
            0
        );
        let _pending = UnixStream::connect(&socket).unwrap();
        let (finished, wait) = crossbeam_channel::bounded::<()>(0);
        let server = thread::spawn(move || {
            // Release an accidentally blocking connect if the deadline regresses.
            let _ = wait.recv_timeout(Duration::from_secs(3));
            drop(listener);
        });

        let timeout = Duration::from_secs(30);
        let started = Instant::now();
        let result =
            daemon_startup_ready(&socket, timeout, timeout - Duration::from_millis(50), None);
        let elapsed = started.elapsed();
        drop(finished);
        server.join().unwrap();
        assert!(matches!(
            result,
            Err(HostedTerminalStartError::HostReadyTimeout { .. })
        ));
        assert!(elapsed < Duration::from_secs(2));
    }

    #[test]
    fn existing_daemon_can_dial_during_the_restore_allowance() {
        use std::os::fd::AsRawFd;

        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("daemon.sock");
        let listener = crate::descriptor::bind(&socket).unwrap();
        // SAFETY: the fixture owns this listening descriptor.
        assert_eq!(
            unsafe { libc::listen(listener.as_raw_fd(), crate::descriptor::ONE_PENDING_BACKLOG) },
            0
        );
        let _pending = UnixStream::connect(&socket).unwrap();
        let server = thread::spawn(move || {
            drop(accept_connection(&listener));
            answer_ready_hello(&mut accept_connection(&listener));
        });

        // Even with the ordinary dial budget spent, the restoring daemon can
        // drain its queue and prove readiness within the startup allowance.
        let started = Instant::now() - DAEMON_READY_TIMEOUT;
        let client = connect_existing_daemon(&socket, started, &DaemonConnect::default())
            .unwrap()
            .unwrap();
        assert_eq!(client.proof, proof("restored"));
        server.join().unwrap();
    }

    fn hold_startup_lease(socket: &Path) -> crate::daemon::HostLease {
        use std::os::unix::fs::OpenOptionsExt;

        let paths = crate::daemon::RuntimePaths {
            directory: socket.parent().unwrap().to_owned(),
            socket: socket.to_owned(),
            lock: socket.with_file_name("cagentsd.lock"),
        };
        std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&paths.lock)
            .unwrap();
        // Match the daemon's explicit unlock: a concurrent fork can still own
        // a copy of the descriptor after this thread drops its copy.
        crate::daemon::HostLease::acquire_for_maintenance(&paths).unwrap()
    }

    #[test]
    fn update_fence_interrupts_ordinary_readiness_but_preserves_admission_and_serving_daemon() {
        const CHILD: &str = "CAGENTS_TEST_UPDATE_READINESS";
        if std::env::var_os(CHILD).is_some() {
            use std::os::unix::process::ExitStatusExt;

            let runtime = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").unwrap());
            let socket = runtime
                .join(crate::instance::runtime_subdirectory())
                .join(crate::terminal_ipc::SOCKET_FILE_NAME);
            std::fs::create_dir(socket.parent().unwrap()).unwrap();
            let update = crate::instance::UiUpdateGuard::acquire().unwrap();
            let _worker_lease = hold_startup_lease(&socket);
            let started = Instant::now();
            let error = ensure_daemon_ready_at(
                &socket,
                crate::notifications::Application::Cagents,
                &DaemonConnect::default(),
            )
            .unwrap_err();
            assert!(matches!(
                error,
                HostedTerminalStartError::UpdateInProgress(_)
            ));
            assert!(crate::instance::is_update_in_progress(&error));
            assert!(matches!(
                connect_existing_daemon(
                    &socket,
                    Instant::now() - DAEMON_READY_TIMEOUT,
                    &DaemonConnect::default()
                ),
                Err(HostedTerminalStartError::UpdateInProgress(_))
            ));
            // This is an already-dispatched launch: a failed child plus the
            // update worker's lease must not look like a restoring daemon.
            let result = start_daemon_at(
                &socket,
                Duration::from_secs(125),
                Path::new("fixture-daemon"),
                false,
                |_| Command::new("false").spawn(),
            );
            assert!(matches!(
                result,
                Err(HostedTerminalStartError::UpdateInProgress(_))
            ));
            assert!(started.elapsed() < Duration::from_secs(2));

            for compatible in [true, false] {
                let listener = crate::descriptor::bind(&socket).unwrap();
                let server = thread::spawn(move || {
                    let (mut stream, _) = crate::descriptor::accept(&listener).unwrap();
                    let request: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
                    assert!(matches!(request.request, ClientRequest::Connect { .. }));
                    let proof = proof("serving-during-review");
                    write_frame(
                        &mut stream,
                        &ServerEnvelope {
                            version: if compatible {
                                PROTOCOL_VERSION
                            } else {
                                PROTOCOL_VERSION + 1
                            },
                            request_id: Some(request.request_id),
                            proof: proof.clone(),
                            message: ServerMessage::Response {
                                response: ServerResponse::Connected {
                                    proof,
                                    resumed: vec![],
                                },
                            },
                        },
                    )
                    .unwrap();
                });
                let result = ensure_daemon_ready_at(
                    &socket,
                    crate::notifications::Application::Cagents,
                    &DaemonConnect::default(),
                );
                if compatible {
                    result.unwrap();
                } else {
                    assert!(matches!(
                        result,
                        Err(HostedTerminalStartError::HostIncompatible { .. })
                    ));
                }
                server.join().unwrap();
                std::fs::remove_file(&socket).unwrap();
            }
            drop(update);
            let _admission = crate::instance::AdmissionFence::acquire().unwrap();
            assert!(
                daemon_startup_ready(
                    &socket,
                    Duration::from_secs(125),
                    Duration::from_secs(60),
                    Some(ExitStatus::from_raw(1 << 8)),
                )
                .unwrap()
                .is_none(),
                "a declared concurrent admission still owns its restoration allowance"
            );

            let listener = crate::descriptor::bind(&socket).unwrap();
            let (finished, wait) = crossbeam_channel::bounded::<()>(0);
            let server = thread::spawn(move || {
                let mut stream = accept_connection(&listener);
                let _: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
                let _ = wait.recv_timeout(Duration::from_secs(6));
            });
            let now = Instant::now();
            let started = now - (crate::upgrade::handoff::STARTUP_BASE - Duration::from_secs(1));
            let result = connect_existing_daemon(&socket, started, &DaemonConnect::default());
            let elapsed = now.elapsed();
            drop(finished);
            server.join().unwrap();
            assert!(matches!(
                result,
                Err(HostedTerminalStartError::HostProtocol(
                    crate::control::ControlError::ReplyTimeout { .. }
                ))
            ));
            assert!(elapsed < Duration::from_secs(3));
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let name = std::thread::current().name().unwrap().to_owned();
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args(["--exact", &name, "--nocapture"])
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", root.path())
            .env("XDG_RUNTIME_DIR", root.path())
            .env(CHILD, "1");
        if let Some(authority) = std::env::var_os(crate::agent_execution::AUTHORITY_ENV) {
            command.env(crate::agent_execution::AUTHORITY_ENV, authority);
        }
        let output = command.output().unwrap();
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// An update's listener that hasn't answered is the update in progress;
    /// any other failure is reported as it was.
    #[test]
    fn an_unanswered_update_listener_reports_the_update_in_progress() {
        let timed_out = updating_listener_error(HostedTerminalStartError::HostProtocol(
            crate::control::ControlError::ReplyTimeout {
                timeout: Duration::from_secs(5),
                error: crate::terminal::ipc::FrameError::Io(io::ErrorKind::WouldBlock.into()),
            },
        ));
        assert!(matches!(
            timed_out,
            HostedTerminalStartError::UpdateInProgress(_)
        ));
        assert!(crate::instance::is_update_in_progress(&timed_out));
        assert!(matches!(
            updating_listener_error(HostedTerminalStartError::HostProtocol(
                crate::control::ControlError::ConnectionClosed
            )),
            HostedTerminalStartError::HostProtocol(crate::control::ControlError::ConnectionClosed)
        ));
        assert!(matches!(
            updating_listener_error(HostedTerminalStartError::HostIncompatible { actual: 1 }),
            HostedTerminalStartError::HostIncompatible { actual: 1 }
        ));
    }

    /// A serving daemon that takes the connection and never answers it is
    /// reported unresponsive, so the window offers its restart; one that
    /// answers clears that.
    #[cfg(feature = "ui")]
    #[test]
    fn an_unanswered_readiness_handshake_reports_the_daemon_unresponsive() {
        const CHILD: &str = "CAGENTS_TEST_UNANSWERED_READINESS";
        if std::env::var_os(CHILD).is_some() {
            let runtime = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").unwrap());
            let socket = runtime
                .join(crate::instance::runtime_subdirectory())
                .join(crate::terminal_ipc::SOCKET_FILE_NAME);
            std::fs::create_dir(socket.parent().unwrap()).unwrap();
            let listener = crate::descriptor::bind(&socket).unwrap();
            for answer in [false, true] {
                let server = thread::scope(|scope| {
                    let server = scope.spawn(|| {
                        let (mut stream, _) = crate::descriptor::accept(&listener).unwrap();
                        let request: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
                        if !answer {
                            // Held, as a hung daemon holds it, until the
                            // client gives up.
                            let _ = read_frame::<ClientEnvelope>(&mut stream);
                            return;
                        }
                        let proof = proof("answering");
                        write_frame(
                            &mut stream,
                            &ServerEnvelope {
                                version: PROTOCOL_VERSION,
                                request_id: Some(request.request_id),
                                proof: proof.clone(),
                                message: ServerMessage::Response {
                                    response: ServerResponse::Connected {
                                        proof,
                                        resumed: vec![],
                                    },
                                },
                            },
                        )
                        .unwrap();
                    });
                    let result = verify_startup_stream(
                        &socket,
                        UnixStream::connect(&socket).unwrap(),
                        &DaemonConnect::default(),
                        |stream| DaemonConnect::default().connect(stream),
                    );
                    assert_eq!(result.is_ok(), answer, "{result:?}");
                    server.join()
                });
                server.unwrap();
                let health = crate::daemon_health::current();
                if answer {
                    assert_eq!(health, crate::daemon_health::State::Responsive);
                } else {
                    assert!(
                        matches!(health, crate::daemon_health::State::Unresponsive { .. }),
                        "{health:?}"
                    );
                }
            }
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let name = std::thread::current().name().unwrap().to_owned();
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args(["--exact", &name, "--nocapture"])
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", root.path())
            .env("XDG_RUNTIME_DIR", root.path())
            .env(CHILD, "1");
        if let Some(authority) = std::env::var_os(crate::agent_execution::AUTHORITY_ENV) {
            command.env(crate::agent_execution::AUTHORITY_ENV, authority);
        }
        let output = command.output().unwrap();
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn unavailable_scope_launcher_falls_back_once() {
        for spawn_error in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let socket = directory.path().join("daemon.sock");
            let mut attempts = Vec::new();
            let mut listener = None;
            start_daemon_at(
                &socket,
                Duration::from_secs(2),
                Path::new("fixture-daemon"),
                true,
                |scoped| {
                    attempts.push(scoped);
                    if scoped && spawn_error {
                        return Err(io::Error::from(io::ErrorKind::NotFound));
                    }
                    if !scoped {
                        listener = Some(crate::descriptor::bind(&socket).unwrap());
                    }
                    Command::new("false").spawn()
                },
            )
            .unwrap();
            assert_eq!(attempts, [true, false]);
        }
    }

    #[test]
    fn failed_scope_and_direct_launch_stop_after_one_fallback() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("daemon.sock");
        let mut attempts = Vec::new();
        let result = start_daemon_at(
            &socket,
            Duration::from_secs(2),
            Path::new("fixture-daemon"),
            true,
            |scoped| {
                attempts.push(scoped);
                Command::new("false").spawn()
            },
        );
        assert!(matches!(
            result,
            Err(HostedTerminalStartError::HostExited { .. })
        ));
        assert_eq!(attempts, [true, false]);
    }

    #[test]
    fn scoped_launch_failure_does_not_replace_a_restoring_daemon() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("daemon.sock");
        let _lease = hold_startup_lease(&socket);
        let mut attempts = Vec::new();
        let result = start_daemon_at(
            &socket,
            Duration::from_millis(75),
            Path::new("fixture-daemon"),
            true,
            |scoped| {
                attempts.push(scoped);
                Command::new("false").spawn()
            },
        );
        assert!(matches!(
            result,
            Err(HostedTerminalStartError::HostReadyTimeout { .. })
        ));
        assert_eq!(attempts, [true]);
    }

    #[test]
    fn existing_daemon_is_preserved_before_launch_selection() {
        for version in [PROTOCOL_VERSION, PROTOCOL_VERSION - 1] {
            let directory = tempfile::tempdir().unwrap();
            let socket = directory.path().join("daemon.sock");
            let listener = crate::descriptor::bind(&socket).unwrap();
            let server = thread::spawn(move || {
                let mut stream = accept_connection(&listener);
                let request: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
                let proof = proof("existing");
                write_frame(
                    &mut stream,
                    &ServerEnvelope {
                        version,
                        request_id: Some(request.request_id),
                        proof: proof.clone(),
                        message: ServerMessage::Response {
                            response: ServerResponse::Connected {
                                proof,
                                resumed: Vec::new(),
                            },
                        },
                    },
                )
                .unwrap();
            });
            let result = ensure_daemon_ready_at(
                &socket,
                crate::notifications::Application::Cagents,
                &DaemonConnect::default(),
            );
            if version == PROTOCOL_VERSION {
                result.unwrap();
            } else {
                assert!(
                    matches!(result, Err(HostedTerminalStartError::HostIncompatible {
                    actual
                }) if actual == version)
                );
            }
            server.join().unwrap();
        }
    }

    #[test]
    fn existing_listener_handshake_waits_out_restoration_with_and_without_checkpoint() {
        use std::io::Write;
        const CHILD: &str = "CAGENTS_TEST_EXISTING_DAEMON_RESTORE";
        const TEST: &str = "terminal::hosted::tests::existing_listener_handshake_waits_out_restoration_with_and_without_checkpoint";
        let Ok(checkpoint) = std::env::var(CHILD) else {
            for checkpoint in [
                "absent",
                "damaged",
                "consumed",
                "selected-reconnects",
                "cold-deadline",
            ] {
                let root = tempfile::tempdir().unwrap();
                std::fs::create_dir(root.path().join("tmp")).unwrap();
                let mut command = Command::new(std::env::current_exe().unwrap());
                command
                    .env_clear()
                    .env(CHILD, checkpoint)
                    .env("HOME", root.path().join("home"))
                    .env("XDG_DATA_HOME", root.path().join("data"))
                    .env("XDG_CONFIG_HOME", root.path().join("config"))
                    .env("XDG_RUNTIME_DIR", root.path().join("run"))
                    .env("TMPDIR", root.path().join("tmp"))
                    .env("PATH", "/usr/bin:/bin")
                    .args(["--exact", TEST, "--nocapture"]);
                if let Some(authority) = std::env::var_os(crate::agent_execution::AUTHORITY_ENV) {
                    command.env(crate::agent_execution::AUTHORITY_ENV, authority);
                }
                assert!(
                    command.status().unwrap().success(),
                    "{checkpoint} checkpoint fixture failed"
                );
            }
            return;
        };
        let upgrade = crate::instance::project_dirs()
            .unwrap()
            .data_local_dir()
            .join("daemon-upgrade");
        let checkpoint_path = upgrade.join("daemon-upgrade.json");
        let contents: &[u8] = match checkpoint.as_str() {
            "absent" | "selected-reconnects" | "cold-deadline" => b"",
            "damaged" => b"damaged checkpoint",
            "consumed" => br#"{"version":1,"terminals":[],"chats":[{}]}"#,
            _ => unreachable!("unknown checkpoint fixture"),
        };
        if !contents.is_empty() {
            use std::os::unix::fs::OpenOptionsExt;
            std::fs::create_dir_all(&upgrade).unwrap();
            std::fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .mode(0o600)
                .open(&checkpoint_path)
                .unwrap()
                .write_all(contents)
                .unwrap();
        }
        // The reply is split across the ordinary handshake budget, lowered
        // here so the start of the reply has to survive the extension.
        let _budget = crate::control::ordinary_budget::quick();
        let restore = crate::control::ordinary_budget::QUICK + Duration::from_millis(600);
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("daemon.sock");
        let listener = crate::descriptor::bind(&socket).unwrap();
        let consume = (checkpoint == "consumed").then(|| checkpoint_path.clone());
        let server = thread::spawn(move || {
            let mut stream = accept_connection(&listener);
            let request: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
            if let Some(path) = consume {
                std::fs::remove_file(path).unwrap();
            }
            let proof = proof("restored-existing");
            let mut reply = Vec::new();
            write_frame(
                &mut reply,
                &ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: Some(request.request_id),
                    proof: proof.clone(),
                    message: ServerMessage::Response {
                        response: ServerResponse::Connected {
                            proof,
                            resumed: Vec::new(),
                        },
                    },
                },
            )
            .unwrap();
            stream.write_all(&reply[..6]).unwrap();
            thread::sleep(restore);
            let _ = stream.write_all(&reply[6..]);
        });
        let result = if matches!(
            checkpoint.as_str(),
            "consumed" | "selected-reconnects" | "cold-deadline"
        ) {
            // Spend the base budget before the fixture starts. After the
            // ordinary hello times out, let the checkpoint, actual listener,
            // or captured cold deadline supply the rest of the wait.
            let started = Instant::now() - STARTUP_BASE;
            let (deadline_floor, reconnects) = match checkpoint.as_str() {
                "selected-reconnects" => (started + STARTUP_BASE, 3),
                "cold-deadline" => (started + STARTUP_BASE + Duration::from_secs(5), 0),
                _ => (started, 0),
            };
            let connect = DaemonConnect::default();
            verify_startup_stream(
                &socket,
                UnixStream::connect(&socket).unwrap(),
                &connect,
                |stream| {
                    startup_hello_with_allowance(
                        &connect,
                        stream,
                        started,
                        deadline_floor,
                        StartupInventory::capture().ok(),
                        || crate::upgrade::handoff::selected_reconnect_allowance(reconnects),
                    )
                },
            )
        } else {
            ensure_daemon_ready_at(
                &socket,
                crate::notifications::Application::Cagents,
                &DaemonConnect::default(),
            )
        };
        server.join().unwrap();
        result.unwrap();
        match checkpoint.as_str() {
            "absent" | "selected-reconnects" | "cold-deadline" => assert!(
                !upgrade.exists(),
                "budget estimation must not create upgrade storage"
            ),
            "damaged" => assert_eq!(std::fs::read(checkpoint_path).unwrap(), contents),
            "consumed" => assert!(!checkpoint_path.exists()),
            _ => unreachable!("unknown checkpoint fixture"),
        }
    }

    /// A fixture daemon whose listener is bound at launch and serves only
    /// after `restore`, as `listener_before_restore` does.
    fn restoring_daemon(
        socket: &Path,
        restore: Duration,
    ) -> impl FnMut(bool) -> io::Result<Child> + use<> {
        let socket = socket.to_owned();
        move |_scoped| {
            let listener = crate::descriptor::bind(&socket).unwrap();
            thread::spawn(move || {
                thread::sleep(restore);
                answer_ready_hello(&mut accept_connection(&listener));
            });
            Command::new("true").spawn()
        }
    }

    fn answer_ready_hello(stream: &mut UnixStream) {
        let request: ClientEnvelope = read_frame(stream).unwrap().unwrap();
        let proof = proof("restored");
        write_frame(
            stream,
            &ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: Some(request.request_id),
                proof: proof.clone(),
                message: ServerMessage::Response {
                    response: ServerResponse::Connected {
                        proof,
                        resumed: Vec::new(),
                    },
                },
            },
        )
        .unwrap();
    }

    #[cfg(not(any(feature = "host", feature = "ui")))]
    #[test]
    fn selected_daemon_hello_keeps_the_admitted_deadline() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("daemon.sock");
        let listener = crate::descriptor::bind(&socket).unwrap();
        let owner = crate::pinned_process::PinnedProcess::open(std::process::id()).unwrap();
        let _budget = crate::control::ordinary_budget::quick();
        let restore = crate::control::ordinary_budget::QUICK + Duration::from_millis(200);
        let server = thread::spawn(move || {
            let mut stream = accept_connection(&listener);
            thread::sleep(restore);
            answer_ready_hello(&mut stream);
        });
        let now = Instant::now();
        let client = join_selected_daemon(
            &socket,
            &owner,
            now - STARTUP_BASE,
            now + Duration::from_secs(5),
            &DaemonConnect::default(),
        )
        .unwrap();
        assert_eq!(client.proof, proof("restored"));
        server.join().unwrap();
    }

    #[test]
    fn launched_daemon_handshake_waits_out_restoration_beyond_five_seconds() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("daemon.sock");
        // The #2400 rehearsal restored 34 sessions in 5.48 s; the CLI's ordinary
        // handshake gave up at 5 s while the startup allowance was far larger.
        // This one test keeps the production budget, so it also fails a
        // handshake bounded by any fixed five seconds, not only by the
        // ordinary budget that the existing-listener test lowers.
        let started = Instant::now();
        start_and_verify_daemon_at(
            &socket,
            Duration::from_secs(30),
            Path::new("fixture-daemon"),
            false,
            &DaemonConnect::default(),
            restoring_daemon(&socket, Duration::from_millis(5_600)),
        )
        .unwrap();
        assert!(started.elapsed() >= Duration::from_millis(5_600));
    }

    /// Readiness hands over the connection whose handshake proved it, so
    /// a caller's next request reaches the daemon without a second accept
    /// and handshake (#3127).
    #[test]
    fn readiness_returns_the_connection_its_handshake_proved() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("daemon.sock");
        let (served_tx, served_rx) = std::sync::mpsc::channel();
        let path = socket.clone();
        let client = start_and_verify_daemon_at(
            &socket,
            Duration::from_secs(5),
            Path::new("fixture-daemon"),
            false,
            &DaemonConnect::default(),
            move |_scoped| {
                let listener = crate::descriptor::bind(&path).unwrap();
                let served_tx = served_tx.clone();
                thread::spawn(move || {
                    let proof = proof("ready");
                    let mut stream = accept_connection(&listener);
                    let connect: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
                    assert!(matches!(connect.request, ClientRequest::Connect { .. }));
                    let send = |stream: &mut UnixStream, request_id, response| {
                        write_frame(
                            stream,
                            &ServerEnvelope {
                                version: PROTOCOL_VERSION,
                                request_id: Some(request_id),
                                proof: proof.clone(),
                                message: ServerMessage::Response { response },
                            },
                        )
                        .unwrap();
                    };
                    send(
                        &mut stream,
                        connect.request_id,
                        ServerResponse::Connected {
                            proof: proof.clone(),
                            resumed: Vec::new(),
                        },
                    );
                    let list: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
                    assert!(matches!(
                        list.request,
                        ClientRequest::ListPage { after: None }
                    ));
                    send(
                        &mut stream,
                        list.request_id,
                        ServerResponse::ListedPage {
                            terminals: Vec::new(),
                            complete: true,
                        },
                    );
                    served_tx.send(()).unwrap();
                });
                Command::new("true").spawn()
            },
        )
        .unwrap();
        let mut client = ControlClient::from_handshake(client, PROTOCOL_VERSION);
        assert_eq!(client.proof(), &proof("ready"));
        assert!(client.list().unwrap().is_empty());
        served_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    }

    #[test]
    fn launched_daemon_that_dies_while_restoring_fails_without_its_allowance() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("daemon.sock");
        let path = socket.clone();
        let started = Instant::now();
        let result = start_and_verify_daemon_at(
            &socket,
            Duration::from_secs(60),
            Path::new("fixture-daemon"),
            false,
            &DaemonConnect::default(),
            move |_scoped| {
                let listener = crate::descriptor::bind(&path).unwrap();
                thread::spawn(move || {
                    thread::sleep(Duration::from_millis(200));
                    drop(listener);
                });
                Command::new("true").spawn()
            },
        );
        assert!(
            matches!(result, Err(HostedTerminalStartError::HostProtocol(_))),
            "{result:?}"
        );
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    fn scope_fixture_lease(root: &Path) -> crate::daemon::lease_handoff::LeaseHandoff {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let paths = crate::daemon::RuntimePaths {
            directory: root.to_owned(),
            socket: root.join("daemon.sock"),
            lock: root.join("cagentsd.lock"),
        };
        let mut lock = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&paths.lock)
            .unwrap();
        write!(lock, "{{\"pid\":{}}}", std::process::id()).unwrap();
        drop(lock);
        crate::daemon::lease_handoff::LeaseHandoff::wait(&paths, std::process::id()).unwrap()
    }

    #[test]
    fn scoped_launch_passes_reserved_lease_through_the_scope_launcher() {
        #[cfg(target_os = "linux")]
        if crate::retained_fixture::run_isolated() {
            return;
        }
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let launcher = root.path().join("systemd-run");
        // The scope launcher executes locally and preserves inherited fds.
        // This fake checks the selected mode and reproduces that exec contract.
        std::fs::write(&launcher, "#!/bin/sh\n[ \"$1\" = --user ] && [ \"$2\" = --scope ] || exit 7\nwhile [ \"$1\" != -- ]; do shift; done\nshift\nexec \"$@\"\n").unwrap();
        std::fs::set_permissions(&launcher, std::fs::Permissions::from_mode(0o700)).unwrap();
        let lease = scope_fixture_lease(root.path());
        let mut command = daemon_launch_command(
            Path::new("/bin/sh"),
            crate::notifications::Application::Cagents,
            true,
        );
        command.env("PATH", root.path()).args([
            "-c",
            "test \"$CAGENTS_DAEMON_LEASE_FD\" = 199 && test -e /dev/fd/199",
        ]);
        unsafe { command.pre_exec(crate::daemon::seal_inherited_descriptors) };
        lease.inherit(&mut command).unwrap();
        assert!(command.status().unwrap().success());
    }

    #[test]
    fn systemd_scope_preserves_environment_arguments_and_isolates_cgroup() {
        #[cfg(target_os = "linux")]
        if crate::retained_fixture::run_isolated() {
            return;
        }
        use std::io::{Read, Seek};

        if !systemd_user_manager_available() {
            return;
        }
        let directory = tempfile::tempdir().unwrap();
        let output = directory.path().join("scope-evidence");
        let lease = scope_fixture_lease(directory.path());
        // Regular files avoid waiting for the background holder to close a pipe.
        let mut stdout = tempfile::tempfile().unwrap();
        let mut stderr = tempfile::tempfile().unwrap();
        let diagnostic = |file: &mut std::fs::File| {
            const LIMIT: u64 = 4096;
            let mut bytes = Vec::new();
            if file
                .rewind()
                .and_then(|_| file.take(LIMIT + 1).read_to_end(&mut bytes))
                .is_err()
            {
                return "[fixture output could not be read]".to_owned();
            }
            let truncated = bytes.len() as u64 > LIMIT;
            bytes.truncate(LIMIT as usize);
            format!(
                "{}{}",
                String::from_utf8_lossy(&bytes),
                if truncated {
                    "\n[truncated after 4096 bytes]"
                } else {
                    ""
                }
            )
        };
        let mut command = daemon_launch_command(
            Path::new("/bin/sh"),
            crate::notifications::Application::Cagents,
            true,
        );
        // This argument and environment value must survive systemd without
        // manager-side variable expansion or replacement by manager state.
        command
            .env("CAGENTS_SCOPE_TEST", "caller-value")
            .args(["-c", "test \"$CAGENTS_DAEMON_LEASE_FD\" = 199 && test -e /proc/self/fd/199 || exit 8; sed -n 's/^0:://p' /proc/self/cgroup > \"$1\"; printf '%s\\n%s\\n' \"$2\" \"$CAGENTS_SCOPE_TEST\" >> \"$1\"; sleep 30 & echo $! >> \"$1\"", "fixture"])
            .arg(&output)
            .arg("$HOME");
        command
            .stdout(stdout.try_clone().unwrap())
            .stderr(stderr.try_clone().unwrap());
        unsafe { command.pre_exec(crate::daemon::seal_inherited_descriptors) };
        lease.inherit(&mut command).unwrap();
        let status = command.status().unwrap();
        assert!(
            status.success(),
            "scope launch failed: {status}; fixed fixture stdout prefix: {:?}; stderr prefix: {:?}",
            diagnostic(&mut stdout),
            diagnostic(&mut stderr)
        );
        let evidence = std::fs::read_to_string(output).unwrap();
        // A detached holder must survive a daemon handoff. Scope launchers
        // return when the main process exits and leave its children in place.
        let holder_pid: i32 = evidence.lines().nth(3).unwrap().parse().unwrap();
        let holder_cgroup = std::fs::read_to_string(format!("/proc/{holder_pid}/cgroup"));
        // SAFETY: this PID belongs to the fixture's own background sleep.
        unsafe { libc::kill(holder_pid, libc::SIGTERM) };
        // Hybrid hosts also list v1 controllers (`1:net_cls:/`); membership
        // is the unified hierarchy's `0::` entry, as in process_scope.
        let unified = |cgroup: &str| {
            cgroup
                .lines()
                .find_map(|line| line.strip_prefix("0::"))
                .unwrap()
                .to_owned()
        };
        let holder_cgroup = unified(&holder_cgroup.unwrap());
        let caller = unified(&std::fs::read_to_string("/proc/self/cgroup").unwrap());
        let mut lines = evidence.lines();
        let scope = lines.next().unwrap();
        assert_ne!(scope, caller);
        assert!(
            scope.contains("cagentsd-") && scope.ends_with(".scope"),
            "{scope}"
        );
        assert_eq!(lines.next(), Some("$HOME"));
        assert_eq!(lines.next(), Some("caller-value"));
        assert_eq!(holder_cgroup, scope);
    }

    #[test]
    fn exited_launcher_waits_for_winners_sequential_restoration() {
        use std::os::unix::process::ExitStatusExt;

        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("daemon.sock");
        let _lease = hold_startup_lease(&socket);
        let timeout = Duration::from_secs(65);
        let loser = Some(ExitStatus::from_raw(1 << 8));
        // Two providers may each consume thirty seconds. The winner owns the
        // inventory throughout; even incomplete lease metadata is not failure.
        assert!(
            daemon_startup_ready(&socket, timeout, Duration::from_secs(30), loser)
                .unwrap()
                .is_none()
        );
        assert!(
            daemon_startup_ready(&socket, timeout, Duration::from_secs(60), loser)
                .unwrap()
                .is_none()
        );
        let _listener = crate::descriptor::bind(&socket).unwrap();
        assert!(
            daemon_startup_ready(&socket, timeout, Duration::from_secs(61), loser)
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn exited_startup_fails_without_owner_and_owner_cannot_extend_deadline() {
        use std::os::unix::process::ExitStatusExt;

        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("daemon.sock");
        let timeout = Duration::from_secs(35);
        let exited = Some(ExitStatus::from_raw(1 << 8));
        assert!(matches!(
            daemon_startup_ready(&socket, timeout, Duration::from_secs(1), exited),
            Err(HostedTerminalStartError::HostExited { .. })
        ));
        let lease = hold_startup_lease(&socket);
        assert!(matches!(
            daemon_startup_ready(&socket, timeout, timeout, exited),
            Err(HostedTerminalStartError::HostReadyTimeout { .. })
        ));
        drop(lease);
        // A stale lock file must not disguise a failed restoration as a winner.
        assert!(matches!(
            daemon_startup_ready(&socket, timeout, Duration::from_secs(2), exited),
            Err(HostedTerminalStartError::HostExited { .. })
        ));
        assert!(matches!(
            daemon_startup_ready(&socket, DAEMON_READY_TIMEOUT, DAEMON_READY_TIMEOUT, None,),
            Err(HostedTerminalStartError::HostReadyTimeout { .. })
        ));
    }

    #[test]
    fn startup_lease_release_does_not_wait_for_concurrent_pre_exec() {
        use std::io::{Read, Write};
        use std::os::{fd::AsRawFd, unix::process::ExitStatusExt};

        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("daemon.sock");
        let lease = hold_startup_lease(&socket);
        let (ready_write, mut ready_read) = UnixStream::pair().unwrap();
        let (gate_read, mut gate_write) = UnixStream::pair().unwrap();
        ready_read
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut command = Command::new("true");
        // SAFETY: the forked child uses only async-signal-safe syscalls and
        // initialized stack buffers until exec. Bound its wait even if the
        // parent test fails before releasing it.
        unsafe {
            command.pre_exec(move || {
                let mut byte = [1_u8];
                loop {
                    if libc::write(ready_write.as_raw_fd(), byte.as_ptr().cast(), 1) == 1 {
                        break;
                    }
                    let error = io::Error::last_os_error();
                    if error.kind() != io::ErrorKind::Interrupted {
                        return Err(error);
                    }
                }
                let mut gate = libc::pollfd {
                    fd: gate_read.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                // Instant uses the async-signal-safe monotonic clock on Unix.
                let deadline = Instant::now() + Duration::from_secs(5);
                loop {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        return Err(io::Error::from_raw_os_error(libc::ETIMEDOUT));
                    }
                    match libc::poll(&mut gate, 1, remaining.as_millis().max(1) as i32) {
                        1 => break,
                        0 => return Err(io::Error::from_raw_os_error(libc::ETIMEDOUT)),
                        _ => {
                            let error = io::Error::last_os_error();
                            if error.kind() != io::ErrorKind::Interrupted {
                                return Err(error);
                            }
                        }
                    }
                }
                loop {
                    match libc::read(gate.fd, byte.as_mut_ptr().cast(), 1) {
                        1 => break,
                        0 => return Err(io::Error::from_raw_os_error(libc::EPIPE)),
                        _ => {
                            let error = io::Error::last_os_error();
                            if error.kind() != io::ErrorKind::Interrupted {
                                return Err(error);
                            }
                        }
                    }
                }
                Ok(())
            });
        }
        let child = thread::spawn(move || command.status().unwrap());
        ready_read.read_exact(&mut [0_u8]).unwrap();
        drop(lease);
        // The child still holds the inherited descriptor here. A bare File
        // drop would leave the lease locked and incorrectly keep startup alive.
        let result = daemon_startup_ready(
            &socket,
            Duration::from_secs(35),
            Duration::from_secs(1),
            Some(ExitStatus::from_raw(1 << 8)),
        );
        gate_write.write_all(&[1]).unwrap();
        assert!(child.join().unwrap().success());
        assert!(
            matches!(result, Err(HostedTerminalStartError::HostExited { .. })),
            "{result:?}"
        );
    }

    fn published_state(visible: bool) -> (HostedPublishedState, Arc<AtomicUsize>) {
        let wake_count = Arc::new(AtomicUsize::new(0));
        let callback_count = Arc::clone(&wake_count);
        let published = HostedPublishedState::new(
            None,
            visible,
            Arc::new(move |_| {
                callback_count.fetch_add(1, Ordering::Relaxed);
            }),
        );
        (published, wake_count)
    }

    #[test]
    fn hidden_agent_activity_coalesces_and_clears_without_presentation_credit() {
        use crate::agent::{Activity, ActivityState, Provider};
        let (published, wakes) = published_state(false);
        let (events, received) = crossbeam_channel::bounded(4);
        let working = Some(Activity {
            provider: Provider::Omp,
            state: ActivityState::Working,
        });
        published.observe_agent_activity(&events, working).unwrap();
        published.observe_agent_activity(&events, working).unwrap();
        assert_eq!(
            received.try_recv().unwrap(),
            TerminalEvent::AgentActivityChanged(working)
        );
        assert!(received.try_recv().is_err());
        assert_eq!(wakes.load(Ordering::Relaxed), 1);
        published.begin_event_drain();
        published.observe_agent_activity(&events, None).unwrap();
        assert_eq!(
            received.try_recv().unwrap(),
            TerminalEvent::AgentActivityChanged(None)
        );
        assert_eq!(wakes.load(Ordering::Relaxed), 2);
        assert_eq!(
            published.snapshot_cursor(),
            crate::terminal_ipc::SUPPRESS_GRID_REPLAY
        );
        assert_eq!(published.acknowledged_generation.load(Ordering::Acquire), 0);
        assert!(published.acknowledgement_rx.try_recv().is_err());
    }

    #[test]
    fn failed_activity_delivery_retains_clear_for_state_reconciliation() {
        use crate::agent::{Activity, ActivityState, Provider};
        let (published, _) = published_state(false);
        let (events, _) = crossbeam_channel::bounded(1);
        *published.agent_activity.lock().unwrap() = Some(Activity {
            provider: Provider::Codex,
            state: ActivityState::Working,
        });
        assert!(published.observe_agent_activity(&events, None).is_err());
        assert_eq!(*published.agent_activity.lock().unwrap(), None);
    }

    #[test]
    fn recovery_metadata_does_not_erase_pushed_activity() {
        use crate::agent::{Activity, ActivityState, Provider};
        let (published, _) = published_state(false);
        let (events, received) = crossbeam_channel::bounded(8);
        let working = Some(Activity {
            provider: Provider::Claude,
            state: ActivityState::Working,
        });
        accept_server_event(
            &events,
            &published,
            1,
            TerminalEvent::AgentActivityChanged(working),
        )
        .unwrap();
        accept_server_event(
            &events,
            &published,
            2,
            TerminalEvent::ResumeHintChanged(Some("new recovery evidence".into())),
        )
        .unwrap();
        assert_eq!(*published.agent_activity.lock().unwrap(), working);
        assert_eq!(received.try_iter().count(), 2, "no invented activity clear");
        accept_server_event(
            &events,
            &published,
            3,
            TerminalEvent::AgentActivityChanged(None),
        )
        .unwrap();
        assert_eq!(*published.agent_activity.lock().unwrap(), None);
    }

    #[test]
    fn hidden_output_observation_ignores_history_and_stale_epochs_without_visual_credit() {
        let (published, wakes) = published_state(false);
        published.observe_activity(Some(crate::model::TerminalOutputActivity {
            sequence: 8,
            last_output_at_unix_ms: 100,
        }));
        assert!(
            !published.take_observed_output(),
            "attach history is not new output"
        );
        assert_eq!(wakes.load(Ordering::Relaxed), 0);
        published.observe_output(0);
        published.observe_output(0);
        assert_eq!(wakes.load(Ordering::Relaxed), 1);
        assert!(
            published.take_observed_output(),
            "the first hidden output must be delivered"
        );
        assert!(!published.take_observed_output());
        published
            .output_observation
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .epoch = 1;
        published.begin_event_drain();
        published.observe_output(0);
        assert!(
            !published.take_observed_output(),
            "an in-flight old scope notification is stale"
        );
        assert_eq!(wakes.load(Ordering::Relaxed), 1);
        published.observe_output(1);
        assert!(
            published.take_observed_output(),
            "acknowledgement rearms an offscreen surface"
        );
        assert_eq!(wakes.load(Ordering::Relaxed), 2);
        assert_eq!(published.generation.load(Ordering::Acquire), 0);
        assert_eq!(published.acknowledged_generation.load(Ordering::Acquire), 0);
        assert!(published.acknowledgement_rx.try_recv().is_err());
        assert_eq!(
            published.snapshot_cursor(),
            crate::terminal_ipc::SUPPRESS_GRID_REPLAY
        );
    }

    #[test]
    fn connection_loss_invalidates_activity_without_discarding_grid_or_high_water() {
        for visible in [false, true] {
            let (published, wakes) = published_state(visible);
            let fact = crate::model::TerminalOutputActivity {
                sequence: 10,
                last_output_at_unix_ms: 1_000,
            };
            published.publish(RenderSnapshot {
                generation: 1,
                activity: Some(fact),
                ..RenderSnapshot::empty()
            });
            let grid = published.snapshot.load_full();
            published.acknowledge(1);
            let before = wakes.load(Ordering::Relaxed);
            published.invalidate_activity();
            assert_eq!(published.activity(), None);
            assert!(Arc::ptr_eq(&grid, &published.snapshot.load_full()));
            assert_eq!(wakes.load(Ordering::Relaxed), before + usize::from(visible));
            published.observe_activity(Some(crate::model::TerminalOutputActivity {
                sequence: 9,
                ..fact
            }));
            assert_eq!(published.activity(), None);
            // A validated same-incarnation descriptor can restore evidence even
            // when no new visual generation needs to cross the wire.
            published.observe_activity(Some(fact));
            assert_eq!(published.activity(), Some(fact));
            published.observe_activity(None);
            published.observe_activity(Some(crate::model::TerminalOutputActivity {
                sequence: 9,
                ..fact
            }));
            assert_eq!(published.activity(), None);
        }
    }

    #[test]
    fn permanent_handshake_failure_waits_for_inbox_space_or_stop() {
        for cancel in [false, true] {
            let (events, inbox) = crossbeam_channel::bounded(1);
            events.send(TerminalEvent::Bell).unwrap();
            let (wakes, wake_rx) = crossbeam_channel::unbounded();
            let published = HostedPublishedState::new(
                Some(proof("old")),
                false,
                Arc::new(move |_| {
                    let _ = wakes.send(());
                }),
            );
            let stop = Arc::new(WorkerStop::default());
            let worker_stop = Arc::clone(&stop);
            let (finished, finish_rx) = crossbeam_channel::bounded(1);
            let worker = thread::spawn(move || {
                let end = reject_handshake(
                    &events,
                    &published,
                    &worker_stop,
                    ProtocolError::new(ProtocolErrorCode::ProofMismatch, "old daemon", false),
                );
                finished.send(end).unwrap();
            });
            wake_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            if cancel {
                stop.request();
            } else {
                assert!(matches!(inbox.recv().unwrap(), TerminalEvent::Bell));
                assert!(matches!(
                    inbox.recv_timeout(Duration::from_secs(5)).unwrap(),
                    TerminalEvent::Error {
                        operation: "connect to cagents daemon",
                        ..
                    }
                ));
            }
            assert_eq!(
                finish_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
                ConnectionEnd::Stop
            );
            worker.join().unwrap();
        }
    }

    fn proof(incarnation: &str) -> HostSessionProof {
        HostSessionProof {
            host_session_id: HostSessionId::new("session"),
            boot_id: BootId::new("boot"),
            host_incarnation: HostIncarnation::new(incarnation),
        }
    }

    fn session() -> TerminalSession {
        TerminalDescriptor::relaunchable(
            TerminalId::new(),
            LaunchRecipe {
                unset_environment: Default::default(),
                program: "/bin/sh".to_owned(),
                arguments: Vec::new(),
                working_directory: PathBuf::from("/"),
                environment: BTreeMap::new(),
            },
            None,
        )
        .session
    }

    fn accept_connection(listener: &UnixListener) -> UnixStream {
        listener.set_nonblocking(true).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match crate::descriptor::accept(listener) {
                Ok((stream, _)) => {
                    stream
                        .set_read_timeout(Some(Duration::from_secs(2)))
                        .unwrap();
                    return stream;
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    assert!(Instant::now() < deadline, "client did not connect");
                    thread::sleep(Duration::from_millis(1));
                }
                Err(error) => panic!("could not accept client: {error}"),
            }
        }
    }

    fn in_private_ready_runtime() -> bool {
        const CHILD: &str = "CAGENTS_TEST_READY_TERMINAL";
        if std::env::var_os(CHILD).is_none() {
            let directory = tempfile::tempdir().unwrap();
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    std::thread::current().name().unwrap(),
                    "--nocapture",
                ])
                .env_clear()
                .env(CHILD, "1")
                .env("HOME", directory.path())
                .env("XDG_RUNTIME_DIR", directory.path())
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return false;
        }
        true
    }

    #[test]
    fn ready_terminal_spawns_or_resumes_on_the_first_connection() {
        if !in_private_ready_runtime() {
            return;
        }
        let socket = daemon_socket_path().unwrap();
        std::fs::create_dir(socket.parent().unwrap()).unwrap();
        let listener = crate::descriptor::bind(&socket).unwrap();
        for resume_existing in [false, true] {
            let session = session();
            let terminal_id = session.id;
            let pinned = proof("ready-terminal");
            let mut descriptor =
                TerminalDescriptor::relaunchable(terminal_id, session.launch.clone(), None);
            descriptor.attached = true;
            let options = TerminalSpawnOptions {
                initially_visible: !resume_existing,
                ..TerminalSpawnOptions::default()
            };
            let (finished, finish) = crossbeam_channel::bounded(1);
            thread::scope(|scope| {
                let server = scope.spawn(|| {
                    let mut stream = accept_connection(&listener);
                    let connect: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
                    assert_eq!(connect.request_id, 1);
                    let ClientRequest::Connect {
                        expected_host,
                        resume,
                    } = connect.request
                    else {
                        panic!("the first request must be Connect");
                    };
                    assert_eq!(expected_host.as_ref(), Some(&pinned));
                    let [cursor] = resume.as_slice() else {
                        panic!("the readiness Connect must carry the terminal cursor");
                    };
                    assert_eq!(cursor.terminal_id, terminal_id);
                    assert_eq!(
                        cursor.generation,
                        if options.initially_visible {
                            0
                        } else {
                            SUPPRESS_GRID_REPLAY
                        }
                    );
                    assert_eq!(cursor.event_sequence, 0);

                    let send = |stream: &mut UnixStream, request_id, message| {
                        write_frame(
                            stream,
                            &ServerEnvelope {
                                version: PROTOCOL_VERSION,
                                request_id,
                                proof: pinned.clone(),
                                message,
                            },
                        )
                        .unwrap();
                    };
                    send(
                        &mut stream,
                        Some(connect.request_id),
                        ServerMessage::Response {
                            response: ServerResponse::Connected {
                                proof: pinned.clone(),
                                resumed: if resume_existing {
                                    vec![descriptor.clone()]
                                } else {
                                    Vec::new()
                                },
                            },
                        },
                    );
                    if resume_existing {
                        // Replay was already queued before the worker took over.
                        send(
                            &mut stream,
                            None,
                            ServerMessage::Event {
                                terminal_id,
                                sequence: 1,
                                event: crate::terminal_ipc::WireTerminalEvent::Bell,
                            },
                        );
                    }
                    let request: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
                    assert_eq!(request.request_id, 2);
                    assert_eq!(request.proof.as_ref(), Some(&pinned));
                    if resume_existing {
                        assert!(matches!(
                            request.request,
                            ClientRequest::SetVisibility { .. }
                        ));
                    } else {
                        assert!(
                            matches!(request.request, ClientRequest::Spawn { session, .. }
                            if session.id == terminal_id)
                        );
                        send(
                            &mut stream,
                            Some(request.request_id),
                            ServerMessage::Response {
                                response: ServerResponse::Spawned {
                                    terminal: descriptor.clone(),
                                },
                            },
                        );
                    }
                    assert_eq!(
                        crate::descriptor::accept(&listener).unwrap_err().kind(),
                        io::ErrorKind::WouldBlock
                    );
                    finish.recv_timeout(Duration::from_secs(5)).unwrap();
                });

                let handle = HostedTerminalHandle::attach_or_spawn_ready(
                    session,
                    options.clone(),
                    Some(pinned.clone()),
                    |_| {},
                )
                .unwrap();
                handle.wait_until_attached(Duration::from_secs(5)).unwrap();
                assert_eq!(handle.current_attachment().unwrap(), Some(pinned.clone()));
                if resume_existing {
                    assert_eq!(
                        handle
                            .events()
                            .recv_timeout(Duration::from_secs(5))
                            .unwrap(),
                        TerminalEvent::Bell
                    );
                }
                finished.send(()).unwrap();
                server.join().unwrap();
                drop(handle);
            });
        }
    }

    #[test]
    fn ready_terminal_retries_only_the_parked_update_refusal() {
        if !in_private_ready_runtime() {
            return;
        }
        let socket = daemon_socket_path().unwrap();
        std::fs::create_dir(socket.parent().unwrap()).unwrap();
        let listener = crate::descriptor::bind(&socket).unwrap();
        for (message, parked) in [
            (crate::terminal_ipc::UPDATE_RESTORING_TERMINALS, true),
            (
                "Daemon upgrade/shutdown is committed; no further control mutations are accepted",
                false,
            ),
        ] {
            thread::scope(|scope| {
                let server = scope.spawn(|| {
                    let mut stream = accept_connection(&listener);
                    let connect: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
                    assert!(matches!(connect.request, ClientRequest::Connect { resume, .. } if resume.len() == 1));
                    write_frame(
                        &mut stream,
                        &ServerEnvelope {
                            version: PROTOCOL_VERSION,
                            request_id: Some(connect.request_id),
                            proof: proof("parked-update"),
                            message: ServerMessage::Error(ProtocolError::new(
                                ProtocolErrorCode::TerminalUnavailable,
                                message,
                                true,
                            )),
                        },
                    )
                    .unwrap();
                });
                let result = TerminalEndpoint::ready(TerminalId::new(), None, true);
                if parked {
                    assert!(result.unwrap().first_handshake.is_none());
                } else {
                    assert!(matches!(
                        result,
                        Err(HostedTerminalStartError::HostProtocol(ControlError::Remote {
                            code: ProtocolErrorCode::TerminalUnavailable,
                            retryable: true,
                            message: refusal,
                        })) if refusal == message
                    ));
                }
                server.join().unwrap();
            });
        }
    }

    #[test]
    fn terminal_identity_is_published_only_after_attachment_acknowledgement() {
        for spawn in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let socket = directory.path().join("daemon.sock");
            let listener = crate::descriptor::bind(&socket).unwrap();
            let session = session();
            let pinned = proof("confirmed");
            let handle = if spawn {
                HostedTerminalHandle::attach_or_spawn_at(
                    socket,
                    session.clone(),
                    TerminalSpawnOptions::default(),
                    Some(pinned.clone()),
                    |_| {},
                )
            } else {
                HostedTerminalHandle::connect_at(socket, session.id, Some(pinned.clone()), |_| {})
            }
            .unwrap();
            assert_eq!(handle.proof(), None);
            let mut stream = accept_connection(&listener);
            let connect: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
            let send = |stream: &mut UnixStream, request_id, response| {
                write_frame(
                    stream,
                    &ServerEnvelope {
                        version: PROTOCOL_VERSION,
                        request_id: Some(request_id),
                        proof: pinned.clone(),
                        message: ServerMessage::Response { response },
                    },
                )
                .unwrap();
            };
            send(
                &mut stream,
                connect.request_id,
                ServerResponse::Connected {
                    proof: pinned.clone(),
                    resumed: Vec::new(),
                },
            );
            let request: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
            assert_eq!(request.proof, Some(pinned.clone()));
            match &request.request {
                ClientRequest::Spawn {
                    session: requested, ..
                } if spawn => {
                    assert_eq!(requested.id, session.id);
                }
                ClientRequest::Attach { terminal_id, .. } if !spawn => {
                    assert_eq!(*terminal_id, session.id);
                }
                other => panic!("unexpected attachment request: {other:?}"),
            }
            // Daemon authentication and sending a fenced request are not proof
            // that the daemon has accepted the exact terminal identity.
            assert_eq!(handle.proof(), None);
            assert!(handle.wait_until_attached(Duration::ZERO).is_err());
            let terminal = TerminalDescriptor {
                screen_lost_after_crash: false,
                session,
                generation: 0,
                event_sequence: 0,
                activity: None,
                agent_activity: None,
                upgrade_sources: Vec::new(),
                upgrade_relaunches: Vec::new(),
                title: None,
                oldest_event_sequence: 1,
                attached: true,
                transcript: None,
            };
            send(
                &mut stream,
                request.request_id,
                if spawn {
                    ServerResponse::Spawned { terminal }
                } else {
                    ServerResponse::Attached { terminal }
                },
            );
            handle.wait_until_attached(Duration::from_secs(2)).unwrap();
            assert_eq!(handle.proof(), Some(pinned));
            assert!(matches!(
                handle
                    .events()
                    .recv_timeout(Duration::from_secs(2))
                    .unwrap(),
                TerminalEvent::ResumeHintChanged(_)
            ));
        }
    }

    #[test]
    fn an_older_daemon_can_refuse_terminal_attention_without_failing_the_pane() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("daemon.sock");
        let listener = crate::descriptor::bind(&socket).unwrap();
        let session = session();
        let terminal_id = session.id;
        let pinned = proof("legacy-read");
        let handle =
            HostedTerminalHandle::connect_at(socket, terminal_id, Some(pinned.clone()), |_| {})
                .unwrap();
        let mut stream = accept_connection(&listener);
        let send = |stream: &mut UnixStream, request_id, message| {
            write_frame(
                stream,
                &ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id,
                    proof: pinned.clone(),
                    message,
                },
            )
            .unwrap();
        };
        let connect: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
        send(
            &mut stream,
            Some(connect.request_id),
            ServerMessage::Response {
                response: ServerResponse::Connected {
                    proof: pinned.clone(),
                    resumed: Vec::new(),
                },
            },
        );
        let attach: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
        assert!(
            matches!(attach.request, ClientRequest::Attach { terminal_id: id, .. } if id == terminal_id)
        );
        send(
            &mut stream,
            Some(attach.request_id),
            ServerMessage::Response {
                response: ServerResponse::Attached {
                    terminal: TerminalDescriptor {
                        session,
                        generation: 0,
                        event_sequence: 0,
                        activity: None,
                        agent_activity: None,
                        upgrade_sources: Vec::new(),
                        upgrade_relaunches: Vec::new(),
                        title: None,
                        oldest_event_sequence: 1,
                        attached: true,
                        transcript: None,
                        screen_lost_after_crash: false,
                    },
                },
            },
        );
        handle.wait_until_attached(Duration::from_secs(2)).unwrap();
        assert!(matches!(
            handle
                .events()
                .recv_timeout(Duration::from_secs(2))
                .unwrap(),
            TerminalEvent::ResumeHintChanged(_)
        ));
        handle.acknowledge_conversation_attention().unwrap();
        let read = loop {
            let request: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
            match request.request {
                ClientRequest::ChatAcknowledge { chat_id, .. } if chat_id == terminal_id => {
                    break request;
                }
                ClientRequest::SetVisibility { .. } => send(
                    &mut stream,
                    Some(request.request_id),
                    ServerMessage::Response {
                        response: ServerResponse::Accepted,
                    },
                ),
                unexpected => panic!("unexpected request before read: {unexpected:?}"),
            }
        };
        send(
            &mut stream,
            Some(read.request_id),
            ServerMessage::Error(ProtocolError::new(
                ProtocolErrorCode::TerminalUnavailable,
                "Exact native chat is not hosted; explicit recovery is required",
                false,
            )),
        );
        send(
            &mut stream,
            None,
            ServerMessage::Event {
                terminal_id,
                sequence: 1,
                event: crate::terminal_ipc::WireTerminalEvent::TitleChanged {
                    title: "still attached".into(),
                },
            },
        );
        assert_eq!(
            handle
                .events()
                .recv_timeout(Duration::from_secs(2))
                .unwrap(),
            TerminalEvent::TitleChanged("still attached".into())
        );
        assert_eq!(handle.current_attachment().unwrap(), Some(pinned));
        handle.input(b"x".to_vec()).unwrap();
        let input: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
        assert!(
            matches!(input.request, ClientRequest::Input { terminal_id: id, bytes } if id == terminal_id && bytes == b"x")
        );
    }

    #[test]
    fn terminal_handshake_survives_timeout_mid_frame() {
        use std::io::Write;

        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("daemon.sock");
        let listener = crate::descriptor::bind(&socket).unwrap();
        let session = session();
        let pinned = proof("split-handshake");
        let handle = HostedTerminalHandle::attach_or_spawn_at(
            socket,
            session.clone(),
            TerminalSpawnOptions::default(),
            Some(pinned.clone()),
            |_| {},
        )
        .unwrap();
        let mut stream = accept_connection(&listener);
        let connect: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
        let mut frame = Vec::new();
        write_frame(
            &mut frame,
            &ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: Some(connect.request_id),
                proof: pinned.clone(),
                message: ServerMessage::Response {
                    response: ServerResponse::Connected {
                        proof: pinned.clone(),
                        resumed: Vec::new(),
                    },
                },
            },
        )
        .unwrap();
        stream.write_all(&frame[..2]).unwrap();
        thread::sleep(HANDSHAKE_POLL_INTERVAL + Duration::from_millis(50));
        stream.write_all(&frame[2..]).unwrap();
        let spawn: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
        let terminal = TerminalDescriptor {
            screen_lost_after_crash: false,
            session,
            generation: 0,
            event_sequence: 0,
            activity: None,
            agent_activity: None,
            upgrade_sources: Vec::new(),
            upgrade_relaunches: Vec::new(),
            title: None,
            oldest_event_sequence: 1,
            attached: true,
            transcript: None,
        };
        write_frame(
            &mut stream,
            &ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: Some(spawn.request_id),
                proof: pinned.clone(),
                message: ServerMessage::Response {
                    response: ServerResponse::Spawned { terminal },
                },
            },
        )
        .unwrap();
        handle.wait_until_attached(Duration::from_secs(2)).unwrap();
        assert_eq!(handle.proof(), Some(pinned));
    }

    #[test]
    fn rejected_spawn_wakes_attachment_waiter_without_consuming_failure_event() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("daemon.sock");
        let listener = crate::descriptor::bind(&socket).unwrap();
        let pinned = proof("rejected");
        let handle = HostedTerminalHandle::attach_or_spawn_at(
            socket,
            session(),
            TerminalSpawnOptions::default(),
            Some(pinned.clone()),
            |_| {},
        )
        .unwrap();
        let mut stream = accept_connection(&listener);
        let connect: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
        write_frame(
            &mut stream,
            &ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: Some(connect.request_id),
                proof: pinned.clone(),
                message: ServerMessage::Response {
                    response: ServerResponse::Connected {
                        proof: pinned.clone(),
                        resumed: Vec::new(),
                    },
                },
            },
        )
        .unwrap();
        let spawn: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
        assert!(matches!(spawn.request, ClientRequest::Spawn { .. }));
        write_frame(
            &mut stream,
            &ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: Some(spawn.request_id),
                proof: pinned,
                message: ServerMessage::Error(ProtocolError::new(
                    ProtocolErrorCode::PermissionDenied,
                    "terminal access denied",
                    false,
                )),
            },
        )
        .unwrap();
        let failure = handle
            .wait_until_attached(Duration::from_secs(2))
            .unwrap_err();
        assert!(failure.contains("terminal access denied"));
        assert_eq!(handle.proof(), None);
        assert!(matches!(
            handle
                .events()
                .recv_timeout(Duration::from_secs(2))
                .unwrap(),
            TerminalEvent::Error {
                operation: "spawn hosted terminal",
                ..
            }
        ));
    }

    fn assert_handshake_stops(message: ServerMessage, correlated: bool) {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("daemon.sock");
        let listener = crate::descriptor::bind(&socket).unwrap();
        let pinned = proof("old");
        let (wake_tx, wake_rx) = crossbeam_channel::unbounded();
        let handle = HostedTerminalHandle::attach_or_spawn_at(
            socket,
            session(),
            TerminalSpawnOptions::default(),
            Some(pinned.clone()),
            move |wake| {
                let _ = wake_tx.send(wake);
            },
        )
        .unwrap();
        handle.input(b"must not replay".to_vec()).unwrap();
        let mut stream = accept_connection(&listener);
        let connect: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
        assert!(matches!(
            connect.request,
            ClientRequest::Connect { expected_host: Some(expected), .. } if expected == pinned
        ));
        let expected_error = match &message {
            ServerMessage::Error(error) => Some(error.message.clone()),
            _ => None,
        };
        write_frame(
            &mut stream,
            &ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: correlated.then_some(connect.request_id),
                proof: proof("new"),
                message,
            },
        )
        .unwrap();

        let events = handle.events();
        assert!(matches!(
            events.recv_timeout(Duration::from_secs(2)).unwrap(),
            TerminalEvent::Error {
                operation: "connect to cagents daemon",
                message,
            } if expected_error.is_none_or(|expected| expected == message)
        ));
        wake_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        // A second receive proves the worker exited, rather than backing off.
        assert_eq!(
            events.recv_timeout(Duration::from_secs(2)),
            Err(crossbeam_channel::RecvTimeoutError::Disconnected)
        );
        assert_eq!(handle.input(vec![b'x']), Err(TerminalSendError::Closed));
        assert_eq!(handle.proof(), None);
        assert!(handle.wait_until_attached(Duration::ZERO).is_err());
        // Not even the queued input or original spawn intent crossed the fence.
        assert_eq!(read_frame::<ClientEnvelope>(&mut stream).unwrap(), None);
        assert!(matches!(
            crate::descriptor::accept(&listener),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock
        ));
    }

    #[test]
    fn stale_handshake_stops_even_when_an_older_daemon_marks_it_retryable() {
        assert_handshake_stops(
            ServerMessage::Error(ProtocolError::new(
                ProtocolErrorCode::ProofMismatch,
                "the request targets a different cagents daemon incarnation",
                true,
            )),
            true,
        );
    }

    #[test]
    fn unsolicited_capacity_refusal_reports_the_daemons_reason() {
        assert_handshake_stops(
            ServerMessage::Error(ProtocolError::new(
                ProtocolErrorCode::QueueFull,
                "the daemon is at client capacity",
                false,
            )),
            false,
        );
    }

    #[test]
    fn non_retryable_handshake_failure_stops_the_client() {
        assert_handshake_stops(
            ServerMessage::Error(ProtocolError::new(
                ProtocolErrorCode::PermissionDenied,
                "terminal access denied",
                false,
            )),
            true,
        );
    }

    #[test]
    fn connected_response_cannot_repin_a_stale_terminal() {
        assert_handshake_stops(
            ServerMessage::Response {
                response: ServerResponse::Connected {
                    proof: proof("new"),
                    resumed: Vec::new(),
                },
            },
            true,
        );
    }

    #[test]
    fn committed_shutdown_waits_for_replacement_before_requesting_recovery() {
        for during_attach in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let socket = directory.path().join("daemon.sock");
            let listener = crate::descriptor::bind(&socket).unwrap();
            let pinned = proof("old");
            let session = session();
            let handle =
                HostedTerminalHandle::connect_at(socket, session.id, Some(pinned.clone()), |_| {})
                    .unwrap();
            let send = |stream: &mut UnixStream, request_id, proof, message| {
                write_frame(
                    stream,
                    &ServerEnvelope {
                        version: PROTOCOL_VERSION,
                        request_id: Some(request_id),
                        proof,
                        message,
                    },
                )
                .unwrap();
            };
            let shutdown = || {
                ServerMessage::Error(ProtocolError::new(
                    ProtocolErrorCode::TerminalUnavailable,
                    "Daemon upgrade/shutdown is committed; no further control mutations are accepted",
                    false,
                ))
            };
            let mut stream = accept_connection(&listener);
            let connect: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
            send(
                &mut stream,
                connect.request_id,
                pinned.clone(),
                ServerMessage::Response {
                    response: ServerResponse::Connected {
                        proof: pinned.clone(),
                        resumed: Vec::new(),
                    },
                },
            );
            let attach: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
            assert!(matches!(attach.request, ClientRequest::Attach { .. }));
            let visibility: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
            assert!(matches!(
                visibility.request,
                ClientRequest::SetVisibility { .. }
            ));
            if !during_attach {
                send(
                    &mut stream,
                    attach.request_id,
                    pinned.clone(),
                    ServerMessage::Response {
                        response: ServerResponse::Attached {
                            terminal: TerminalDescriptor {
                                screen_lost_after_crash: false,
                                session,
                                generation: 0,
                                event_sequence: 0,
                                oldest_event_sequence: 1,
                                attached: true,
                                transcript: None,
                                activity: None,
                                agent_activity: None,
                                upgrade_sources: Vec::new(),
                                upgrade_relaunches: Vec::new(),
                                title: None,
                            },
                        },
                    },
                );
                handle.wait_until_attached(Duration::from_secs(2)).unwrap();
            }
            send(
                &mut stream,
                if during_attach {
                    attach.request_id
                } else {
                    visibility.request_id
                },
                pinned.clone(),
                shutdown(),
            );

            // The old daemon may still own the socket while it drains. Its
            // handshake refusal must not destroy the UI runtime either.
            let mut draining = accept_connection(&listener);
            let connect: ClientEnvelope = read_frame(&mut draining).unwrap().unwrap();
            assert!(matches!(connect.request,
                ClientRequest::Connect { expected_host: Some(ref expected), .. } if expected == &pinned));
            send(
                &mut draining,
                connect.request_id,
                pinned.clone(),
                shutdown(),
            );

            let mut replacement = accept_connection(&listener);
            let connect: ClientEnvelope = read_frame(&mut replacement).unwrap().unwrap();
            assert!(matches!(connect.request,
                ClientRequest::Connect { expected_host: Some(ref expected), .. } if expected == &pinned));
            assert!(
                handle
                    .events()
                    .try_iter()
                    .all(|event| !matches!(event, TerminalEvent::Error { .. }))
            );
            // Queued input must never cross into a new incarnation. Recovery
            // must instead go through the UI's authenticated lineage checks.
            handle.input(b"must not replay".to_vec()).unwrap();
            send(
                &mut replacement,
                connect.request_id,
                proof("replacement"),
                ServerMessage::Error(ProtocolError::new(
                    ProtocolErrorCode::ProofMismatch,
                    "daemon was replaced",
                    false,
                )),
            );
            assert!(matches!(
                handle
                    .events()
                    .recv_timeout(Duration::from_secs(2))
                    .unwrap(),
                TerminalEvent::Error {
                    operation: "connect to cagents daemon",
                    ..
                }
            ));
            assert_eq!(
                handle.events().recv_timeout(Duration::from_secs(2)),
                Err(crossbeam_channel::RecvTimeoutError::Disconnected)
            );
            assert_eq!(
                read_frame::<ClientEnvelope>(&mut replacement).unwrap(),
                None
            );
        }
    }

    #[test]
    fn unavailable_terminal_is_not_a_committed_daemon_shutdown() {
        assert!(!is_committed_daemon_shutdown(&ProtocolError::new(
            ProtocolErrorCode::TerminalUnavailable,
            "terminal process is unavailable",
            false,
        )));
    }

    #[test]
    fn transient_disconnect_and_retryable_handshake_preserve_same_host_reconnect() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("daemon.sock");
        let listener = crate::descriptor::bind(&socket).unwrap();
        let pinned = proof("same");
        let terminal_id = TerminalId::new();
        let handle =
            HostedTerminalHandle::connect_at(socket, terminal_id, Some(pinned.clone()), |_| {})
                .unwrap();
        handle.input(vec![b'x']).unwrap();

        for attempt in 0..3 {
            let mut stream = accept_connection(&listener);
            let connect: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
            assert!(matches!(
                connect.request,
                ClientRequest::Connect { expected_host: Some(expected), .. } if expected == pinned
            ));
            if attempt == 0 {
                // EOF before the handshake remains a transient transport error.
                continue;
            }
            let message = if attempt == 1 {
                ServerMessage::Error(ProtocolError::new(
                    ProtocolErrorCode::QueueFull,
                    "daemon is busy",
                    true,
                ))
            } else {
                ServerMessage::Response {
                    response: ServerResponse::Connected {
                        proof: pinned.clone(),
                        resumed: Vec::new(),
                    },
                }
            };
            write_frame(
                &mut stream,
                &ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: Some(connect.request_id),
                    proof: pinned.clone(),
                    message,
                },
            )
            .unwrap();
            if attempt == 1 {
                assert!(matches!(
                    handle
                        .events()
                        .recv_timeout(Duration::from_secs(2))
                        .unwrap(),
                    TerminalEvent::Error { .. }
                ));
                continue;
            }
            let attach: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
            assert_eq!(attach.proof, Some(pinned.clone()));
            assert!(matches!(
                attach.request,
                ClientRequest::Attach { terminal_id: id, .. } if id == terminal_id
            ));
            let visibility: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
            assert!(matches!(
                visibility.request,
                ClientRequest::SetVisibility { .. }
            ));
            let input: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
            assert_eq!(input.proof, Some(pinned.clone()));
            assert!(matches!(
                input.request,
                ClientRequest::Input { terminal_id: id, bytes }
                    if id == terminal_id && bytes == *b"x"
            ));
            assert_eq!(handle.proof(), None);
            drop(handle);
            break;
        }
    }

    #[test]
    fn hidden_semantic_events_wake_and_are_drainable_without_visual_wakes() {
        let (published, wake_count) = published_state(false);
        let (event_tx, event_rx) = crossbeam_channel::bounded(EVENT_CAPACITY);

        published.publish(RenderSnapshot::detached(7));
        assert_eq!(wake_count.load(Ordering::Relaxed), 0);
        assert_eq!(published.acknowledged_generation.load(Ordering::Acquire), 0);

        let exited = TerminalEvent::Exited {
            exit_code: 1,
            signal: None,
            intentional: false,
        };
        let error = TerminalEvent::Error {
            operation: "read hosted terminal",
            message: "connection closed".to_owned(),
        };
        accept_server_event(&event_tx, &published, 1, exited.clone()).unwrap();
        accept_server_event(&event_tx, &published, 2, error.clone()).unwrap();

        assert_eq!(wake_count.load(Ordering::Relaxed), 1);
        published.begin_event_drain();
        assert_eq!(event_rx.try_iter().collect::<Vec<_>>(), vec![exited, error]);
        assert_eq!(published.acknowledged_generation.load(Ordering::Acquire), 0);
    }

    #[test]
    fn semantic_wakes_coalesce_at_queue_capacity_and_rearm_after_drain() {
        let (published, wake_count) = published_state(false);
        let (event_tx, event_rx) = crossbeam_channel::bounded(EVENT_CAPACITY);

        for sequence in 1..=EVENT_CAPACITY as u64 {
            accept_server_event(&event_tx, &published, sequence, TerminalEvent::Bell).unwrap();
        }
        assert_eq!(wake_count.load(Ordering::Relaxed), 1);
        assert!(matches!(
            accept_server_event(
                &event_tx,
                &published,
                EVENT_CAPACITY as u64 + 1,
                TerminalEvent::Bell
            ),
            Err(TrySendError::Full(TerminalEvent::Bell))
        ));
        assert_eq!(wake_count.load(Ordering::Relaxed), 1);

        published.begin_event_drain();
        assert_eq!(event_rx.try_iter().count(), EVENT_CAPACITY);
        accept_server_event(
            &event_tx,
            &published,
            EVENT_CAPACITY as u64 + 1,
            TerminalEvent::Bell,
        )
        .unwrap();

        assert_eq!(wake_count.load(Ordering::Relaxed), 2);
        assert_eq!(event_rx.try_recv(), Ok(TerminalEvent::Bell));
    }

    /// A published state whose wake callback records the generation of every
    /// wake it emits, so a test can assert what the UI was actually told
    /// rather than only how often it was woken.
    fn recording_published_state(
        visible: bool,
    ) -> (HostedPublishedState, impl Fn() -> Vec<u64> + Clone) {
        let announced = Arc::new(Mutex::new(Vec::new()));
        let recorder = Arc::clone(&announced);
        let published = HostedPublishedState::new(
            None,
            visible,
            Arc::new(move |wake: TerminalWake| {
                recorder
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .push(wake.generation);
            }),
        );
        (published, move || {
            announced
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .clone()
        })
    }

    fn published_grid(generation: u64, text: &str) -> RenderSnapshot {
        use crate::terminal::{CellSnapshot, CellText, RowSnapshot};
        RenderSnapshot {
            generation,
            columns: 1,
            rows: 1,
            lines: vec![Arc::new(RowSnapshot {
                wrapped: false,
                hyperlinks: Vec::new(),
                cells: vec![CellSnapshot {
                    text: CellText::new(text),
                    ..CellSnapshot::default()
                }],
            })]
            .into(),
            ..RenderSnapshot::empty()
        }
    }

    #[test]
    fn visual_and_semantic_wake_edges_are_independent() {
        let (published, wake_count) = published_state(true);
        let (event_tx, _event_rx) = crossbeam_channel::bounded(EVENT_CAPACITY);

        published.publish(RenderSnapshot::detached(1));
        accept_server_event(&event_tx, &published, 1, TerminalEvent::Bell).unwrap();

        assert_eq!(wake_count.load(Ordering::Relaxed), 2);
        assert_eq!(published.announced_generation.load(Ordering::Acquire), 1);
        assert!(published.semantic_wake_pending.load(Ordering::Acquire));
        published.begin_event_drain();
        assert_eq!(published.announced_generation.load(Ordering::Acquire), 1);
        assert!(!published.semantic_wake_pending.load(Ordering::Acquire));
        assert_eq!(published.acknowledged_generation.load(Ordering::Acquire), 0);
    }

    /// The defect this protects against: a wake the UI was handed but never
    /// answered with a draw - the card was not mounted in the view that wake
    /// produced - used to suppress every later generation, so the terminal
    /// stayed frozen until an unrelated pointer event repainted the widget
    /// from this snapshot.
    #[test]
    fn a_generation_no_draw_answered_does_not_silence_the_next_one() {
        let (published, announced) = recording_published_state(true);

        published.publish(published_grid(1, "a"));
        assert_eq!(announced(), vec![1]);

        published.publish(published_grid(2, "b"));

        assert_eq!(announced(), vec![1, 2]);
        assert_eq!(published.snapshot.load().lines[0].cells[0].text, "b");
        // The draw that second wake produces is what returns the redraw credit
        // the daemon withholds its next capture for.
        published.acknowledge(2);
        assert_eq!(published.acknowledgement_rx.try_recv(), Ok(()));
    }

    /// A terminal at full output rate must still cost one wake per drawn
    /// frame, which is the reason the announcement is a watermark rather than
    /// an unconditional edge: a capture that also carries a new activity fact
    /// is still one repaint.
    #[test]
    fn a_published_generation_is_announced_once_even_when_its_activity_changed() {
        let (published, announced) = recording_published_state(true);

        published.publish(RenderSnapshot {
            activity: Some(crate::model::TerminalOutputActivity {
                sequence: 7,
                last_output_at_unix_ms: 1,
            }),
            ..published_grid(1, "a")
        });

        assert_eq!(announced(), vec![1]);
        assert_eq!(published.activity().map(|fact| fact.sequence), Some(7));
    }

    /// Reveal owes the UI a repaint that no generation can carry: the grid it
    /// holds is a detached marker, or one the UI drew before it was hidden.
    /// The announcement for that generation has already been spent.
    #[test]
    fn a_reveal_announces_a_repaint_after_an_unanswered_generation() {
        let (published, announced) = recording_published_state(true);

        published.publish(published_grid(1, "a"));
        published.set_visible(false);
        published.set_visible(true);

        assert_eq!(announced(), vec![1, 1]);
    }

    fn frame_text(published: &HostedPublishedState) -> Option<String> {
        let frame = published.frame();
        (!frame.detached).then(|| frame.lines[0].cells[0].text.as_str().to_owned())
    }

    /// Hibernating gives up the grid as far as the protocol is concerned, and
    /// only that far: the pane goes on showing it until a live one arrives.
    #[test]
    fn a_hibernated_view_draws_its_last_grid_until_a_live_one_replaces_it() {
        let (published, _wake_count) = published_state(true);
        published.publish(published_grid(3, "a"));

        published.hibernate();
        assert!(published.snapshot.load().detached);
        assert_eq!(frame_text(&published).as_deref(), Some("a"));

        // Coming back still asks the daemon for a whole grid, because the
        // kept one is a picture and no longer a base for deltas.
        published.set_visible(true);
        assert_eq!(published.snapshot_cursor(), 0);
        assert_eq!(frame_text(&published).as_deref(), Some("a"));

        // Hibernated again before that grid arrived, it keeps the picture.
        published.hibernate();
        assert_eq!(frame_text(&published).as_deref(), Some("a"));

        // The same generation repopulates the view, and nothing stale is
        // held once it has.
        published.set_visible(true);
        published.publish(published_grid(3, "b"));
        assert_eq!(frame_text(&published).as_deref(), Some("b"));
        assert!(published.retained.load().is_none());
    }

    #[test]
    fn hibernated_grid_expires_releases_memory_and_reveals_from_a_full_snapshot() {
        let (published, _) = published_state(true);
        published.publish(published_grid(3, "before"));
        let old = Arc::downgrade(&published.snapshot.load_full());
        let now = Instant::now();
        published.hibernate_at(now);
        assert!(old.upgrade().is_some());
        assert_eq!(frame_text(&published).as_deref(), Some("before"));
        published.expire_retained(now + RETAINED_FRAME_TTL - Duration::from_nanos(1));
        assert!(old.upgrade().is_some());
        published.expire_retained(now + RETAINED_FRAME_TTL);
        assert!(
            old.upgrade().is_none(),
            "the cold terminal still owns its old grid"
        );
        assert!(published.retained.load().is_none());
        published.set_visible(true);
        assert_eq!(published.snapshot_cursor(), 0);
        assert!(published.frame().detached);
        published.publish(published_grid(3, "after"));
        assert_eq!(frame_text(&published).as_deref(), Some("after"));
    }

    #[test]
    fn idle_and_saturated_workers_wake_to_release_an_expired_grid() {
        for saturated in [false, true] {
            let (published, _) = published_state(true);
            published.publish(published_grid(3, "before"));
            let old = Arc::downgrade(&published.snapshot.load_full());
            let stop = WorkerStop::default();
            let (_command_tx, command_rx) = crossbeam_channel::bounded(COMMAND_CAPACITY);
            let (_server_tx, server_rx) = crossbeam_channel::bounded(EVENT_CAPACITY);
            published.hibernate_at(Instant::now() - RETAINED_FRAME_TTL);
            // Publication wakes a worker that might already be waiting before
            // the UI's Hibernate call finishes. It does not grant redraw credit.
            assert_eq!(published.acknowledgement_rx.try_recv(), Ok(()));
            assert_eq!(published.acknowledged_generation.load(Ordering::Acquire), 0);
            let work = if saturated {
                wait_for_server_or_stop(&stop, &server_rx, &published)
            } else {
                wait_for_client_work(&stop, &command_rx, &server_rx, &published)
            };
            assert!(matches!(work, ClientWork::RetainedExpired));
            published.expire_retained(Instant::now());
            assert!(old.upgrade().is_none());
            assert!(published.retained.load().is_none());
        }
    }

    #[test]
    fn a_view_with_nothing_to_show_keeps_nothing_when_hibernated() {
        // Never painted: there is no last grid.
        let (published, _wake_count) = published_state(true);
        published.hibernate();
        assert!(published.retained.load().is_none());
        assert_eq!(frame_text(&published), None);

        // A terminal that could not be attached has no next frame for an old
        // picture to stand in for.
        let (published, _wake_count) = published_state(true);
        published.publish(published_grid(1, "a"));
        published.hibernate();
        published.mark_detached();
        assert_eq!(frame_text(&published), None);
    }

    #[test]
    fn reconnect_visibility_vote_tracks_current_handle_state() {
        let (published, _wake_count) = published_state(false);

        assert_eq!(published.desired_visibility(), TerminalVisibility::Hidden);
        published.set_visible(true);
        assert_eq!(published.desired_visibility(), TerminalVisibility::Visible);
        published.set_visible(false);
        assert_eq!(published.desired_visibility(), TerminalVisibility::Hidden);
        published.hibernate();
        assert_eq!(
            published.desired_visibility(),
            TerminalVisibility::Hibernated
        );
    }

    #[test]
    fn requested_stop_preempts_a_carried_shutdown_before_reconnect() {
        let stop = WorkerStop::default();
        let (_command_tx, command_rx) = crossbeam_channel::bounded(COMMAND_CAPACITY);
        let (completed_tx, _completed_rx) = crossbeam_channel::bounded(1);
        let mut carried = Some(ClientCommand::ShutdownTerminal(completed_tx));

        stop.request();

        assert_eq!(
            wait_before_reconnect(&stop, &command_rx, &mut carried, MAX_RECONNECT_DELAY,),
            ConnectionEnd::Stop
        );
        assert!(matches!(carried, Some(ClientCommand::ShutdownTerminal(_))));
    }

    #[test]
    fn queued_input_wakes_client_without_waiting_for_server_io() {
        let stop = WorkerStop::default();
        let (command_tx, command_rx) = crossbeam_channel::bounded(COMMAND_CAPACITY);
        let (_server_tx, server_rx) = crossbeam_channel::bounded(EVENT_CAPACITY);
        let (published, _) = published_state(true);
        command_tx
            .try_send(ClientCommand::Input(vec![b'x']))
            .unwrap();

        assert!(matches!(
            wait_for_client_work(&stop, &command_rx, &server_rx, &published),
            ClientWork::Command(ClientCommand::Input(bytes)) if bytes == *b"x"
        ));
    }

    #[test]
    fn redraw_credit_wakes_idle_client_and_coalesces_to_latest_generation() {
        let stop = WorkerStop::default();
        let (_command_tx, command_rx) = crossbeam_channel::bounded(COMMAND_CAPACITY);
        let (_server_tx, server_rx) = crossbeam_channel::bounded(EVENT_CAPACITY);
        let (published, _) = published_state(true);

        published.acknowledge(1);
        published.acknowledge(2);
        published.acknowledge(1);
        assert!(matches!(
            wait_for_client_work(&stop, &command_rx, &server_rx, &published),
            ClientWork::Acknowledge
        ));
        assert_eq!(published.acknowledged_generation.load(Ordering::Acquire), 2);
        assert_eq!(
            published.acknowledgement_rx.try_recv(),
            Err(TryRecvError::Empty)
        );
        published.acknowledge(2);
        assert_eq!(
            published.acknowledgement_rx.try_recv(),
            Err(TryRecvError::Empty)
        );
        published.acknowledge(3);
        assert!(matches!(
            wait_for_client_work(&stop, &command_rx, &server_rx, &published),
            ClientWork::Acknowledge
        ));
    }

    #[test]
    fn progressive_snapshots_return_redraw_credit_without_mouse_or_keyboard_input() {
        use crate::terminal::{CellSnapshot, CellText, RowSnapshot};

        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("daemon.sock");
        let listener = crate::descriptor::bind(&socket).unwrap();
        let session = session();
        let terminal_id = session.id;
        let pinned = proof("progressive");
        let (wake_tx, wake_rx) = crossbeam_channel::unbounded();
        let handle = HostedTerminalHandle::connect_at(
            socket,
            terminal_id,
            Some(pinned.clone()),
            move |wake| {
                let _ = wake_tx.send(wake);
            },
        )
        .unwrap();
        let mut stream = accept_connection(&listener);
        let connect: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
        let send = |stream: &mut UnixStream, request_id, message| {
            write_frame(
                stream,
                &ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id,
                    proof: pinned.clone(),
                    message,
                },
            )
            .unwrap();
        };
        send(
            &mut stream,
            Some(connect.request_id),
            ServerMessage::Response {
                response: ServerResponse::Connected {
                    proof: pinned.clone(),
                    resumed: vec![TerminalDescriptor {
                        screen_lost_after_crash: false,
                        session,
                        generation: 0,
                        event_sequence: 0,
                        activity: None,
                        agent_activity: None,
                        upgrade_sources: Vec::new(),
                        upgrade_relaunches: Vec::new(),
                        title: None,
                        oldest_event_sequence: 1,
                        attached: true,
                        transcript: None,
                    }],
                },
            },
        );
        let visibility: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
        assert!(matches!(
            visibility.request,
            ClientRequest::SetVisibility { .. }
        ));
        send(
            &mut stream,
            Some(visibility.request_id),
            ServerMessage::Response {
                response: ServerResponse::Accepted,
            },
        );

        let mut previous = RenderSnapshot::empty();
        for (index, text) in ["a", "b", "c"].into_iter().enumerate() {
            let generation = index as u64 + 1;
            send(
                &mut stream,
                None,
                ServerMessage::Redraw {
                    terminal_id,
                    generation,
                },
            );
            let request: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
            assert!(matches!(
                request.request,
                ClientRequest::Snapshot { terminal_id: id, after_generation }
                    if id == terminal_id && after_generation == generation - 1
            ));
            let snapshot = RenderSnapshot {
                generation,
                columns: 1,
                rows: 1,
                lines: vec![Arc::new(RowSnapshot {
                    wrapped: false,
                    hyperlinks: Vec::new(),
                    cells: vec![CellSnapshot {
                        text: CellText::new(text),
                        ..CellSnapshot::default()
                    }],
                })]
                .into(),
                ..RenderSnapshot::empty()
            };
            send(
                &mut stream,
                Some(request.request_id),
                ServerMessage::Response {
                    response: ServerResponse::Snapshot {
                        terminal_id,
                        snapshot: Some(TerminalSnapshot::diff(&snapshot, &previous)),
                    },
                },
            );
            // Confirming the resumed attachment also wakes the view once,
            // before any frame, so its owner sees the attachment is current.
            let wake =
                std::iter::repeat_with(|| wake_rx.recv_timeout(Duration::from_secs(2)).unwrap())
                    .find(|wake| wake.generation != 0)
                    .unwrap();
            assert_eq!(wake.generation, generation);
            let observed = handle.snapshot();
            assert_eq!(observed.lines[0].cells[0].text, text);
            handle.acknowledge_redraw(observed.generation);
            let ack: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
            assert!(matches!(
                ack.request,
                ClientRequest::AcknowledgeRedraw { terminal_id: id, generation: acknowledged }
                    if id == terminal_id && acknowledged == generation
            ));
            send(
                &mut stream,
                Some(ack.request_id),
                ServerMessage::Response {
                    response: ServerResponse::Accepted,
                },
            );
            previous = snapshot;
        }

        // Repaint traffic already in flight must not rebuild a hibernated
        // view, even when another subscriber keeps this terminal visible.
        handle.hibernate().unwrap();
        let hibernate: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
        assert!(matches!(hibernate.request, ClientRequest::Hibernate { .. }));
        let mut background = previous.clone();
        background.generation += 1;
        send(
            &mut stream,
            None,
            ServerMessage::Snapshot {
                terminal_id,
                snapshot: TerminalSnapshot::full(&background),
            },
        );
        send(
            &mut stream,
            None,
            ServerMessage::Redraw {
                terminal_id,
                generation: background.generation,
            },
        );
        send(
            &mut stream,
            None,
            ServerMessage::Event {
                terminal_id,
                sequence: 1,
                event: crate::terminal_ipc::WireTerminalEvent::Bell,
            },
        );
        assert_eq!(
            handle
                .events()
                .recv_timeout(Duration::from_secs(2))
                .unwrap(),
            TerminalEvent::Bell
        );
        assert!(handle.snapshot().detached);
        assert_eq!(handle.generation(), previous.generation);
        // The pane keeps showing the grid it hibernated with.
        assert_eq!(handle.frame().lines[0].cells[0].text, "c");

        // Resume before the old hibernate ACK arrives. It must not override
        // the newer visibility, and the same retained generation must restore
        // successfully without requiring another byte of process output.
        handle.restore(true).unwrap();
        let resume: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
        assert!(matches!(
            resume.request,
            ClientRequest::Resume { visible: true, .. }
        ));
        for request_id in [hibernate.request_id, resume.request_id] {
            send(
                &mut stream,
                Some(request_id),
                ServerMessage::Response {
                    response: ServerResponse::Accepted,
                },
            );
        }
        send(
            &mut stream,
            None,
            ServerMessage::Redraw {
                terminal_id,
                generation: previous.generation,
            },
        );
        let repaint: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
        assert!(matches!(
            repaint.request,
            ClientRequest::Snapshot {
                after_generation: 0,
                ..
            }
        ));
        send(
            &mut stream,
            Some(repaint.request_id),
            ServerMessage::Response {
                response: ServerResponse::Snapshot {
                    terminal_id,
                    snapshot: Some(TerminalSnapshot::full(&previous)),
                },
            },
        );
        send(
            &mut stream,
            None,
            ServerMessage::Event {
                terminal_id,
                sequence: 2,
                event: crate::terminal_ipc::WireTerminalEvent::Bell,
            },
        );
        assert_eq!(
            handle
                .events()
                .recv_timeout(Duration::from_secs(2))
                .unwrap(),
            TerminalEvent::Bell
        );
        let restored = handle.snapshot();
        assert!(!restored.detached);
        assert_eq!(restored.generation, previous.generation);
        assert_eq!(restored.lines[0].cells[0].text, "c");
        drop(handle);
    }

    #[test]
    fn requested_stop_wakes_server_only_wait_at_request_saturation() {
        let (published, _) = published_state(true);
        let stop = WorkerStop::default();
        let (_server_tx, server_rx) = crossbeam_channel::bounded(EVENT_CAPACITY);

        stop.request();

        assert!(matches!(
            wait_for_server_or_stop(&stop, &server_rx, &published),
            ClientWork::Stop
        ));
    }
}
