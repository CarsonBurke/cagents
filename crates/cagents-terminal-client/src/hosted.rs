use std::{
    collections::{BTreeMap, VecDeque},
    io,
    net::Shutdown,
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use arc_swap::{ArcSwap, ArcSwapOption};
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, TrySendError};

use cagents::model::{DaemonRun, DaemonTurn, HostSessionProof, TerminalId, TerminalSession};

use cagents::terminal::{
    HostedTerminalStartError, KeyAction, KeyInput, MouseInput, PasteOrigin, RenderSnapshot,
    TerminalEvent, TerminalSendError, TerminalSize, TerminalWake,
    client_session::{
        DeadlineReader, DeadlineWriter, Greeting, HandshakeError, ReplyError, connect_until,
        validate_handshake,
    },
    ipc::{
        ClientEnvelope, ClientRequest, DAEMON_TAKING_OVER, FrameCodec, FrameError, MAX_FRAME_BYTES,
        MAX_INPUT_BYTES, PROTOCOL_VERSION, ProtocolError, ProtocolErrorCode, ResumeCursor,
        RetryAdvice, SUPPRESS_GRID_REPLAY, ServerEnvelope, ServerMessage, ServerResponse,
        TerminalDescriptor, TerminalScroll, TerminalSnapshot, TerminalSpawnOptions,
        TerminalVisibility, WireTerminalSize,
        capabilities::{Capabilities, Capability, Hello, Trailer},
        named::{
            AttachCheckedTerminal, AttachCheckedTerminalReply, Frame, Leaving, NamedEnvelope,
            Operation,
        },
    },
    typing::{NumberedInput, TypedInput, Typing, TypingReply},
};

mod outbox;
use outbox::{Outbox, Stopped};
mod typist;
use typist::{Account, Typist};

// A last-frame placeholder only covers rapid navigation and the reveal
// round trip. Cold terminals must release it even when no new output arrives.
const RETAINED_FRAME_TTL: Duration = Duration::from_secs(5);
const COMMAND_CAPACITY: usize = 256;
const EVENT_CAPACITY: usize = 256;
const MAX_IN_FLIGHT_REQUESTS: usize = 64;
// Used only while authenticating, before the terminal is attached or accepts
// input. Connected clients are wake-driven by `wait_for_client_work`.
const HANDSHAKE_POLL_INTERVAL: Duration = Duration::from_millis(100);
/// The pause before reaching for the daemon again, which doubles up to one of
/// the next two. A daemon that takes over from another is usually there at once.
const INITIAL_RECONNECT_DELAY: Duration = Duration::from_millis(25);
const MAX_RECONNECT_DELAY: Duration = Duration::from_millis(250);
/// Reaching for a daemon on another device can open a connection to that device.
const MAX_DEVICE_RECONNECT_DELAY: Duration = Duration::from_secs(1);
/// How long one connection has to say who it is and attach the terminal, and
/// how long a terminal that was never attached is tried for.
const ATTACHMENT_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a terminal that was attached is looked for before its view gives
/// up on it. A daemon that takes over from another has ten seconds to serve.
const RECONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// How long a connection that takes nothing more is still read, for the
/// answers and the last word that were on their way.
const LAST_WORDS_TIMEOUT: Duration = Duration::from_secs(1);

type WakeCallback = dyn Fn(TerminalWake) + Send + Sync + 'static;

struct WorkerStop {
    requested: AtomicBool,
    notification_tx: Sender<()>,
    notification_rx: Receiver<()>,
    connection: Mutex<Option<UnixStream>>,
}

impl Default for WorkerStop {
    fn default() -> Self {
        let (notification_tx, notification_rx) = crossbeam_channel::bounded(1);
        Self {
            requested: AtomicBool::new(false),
            notification_tx,
            notification_rx,
            connection: Mutex::new(None),
        }
    }
}

impl WorkerStop {
    fn request(&self) {
        self.requested.store(true, Ordering::Release);
        if let Ok(connection) = self.connection.lock()
            && let Some(connection) = connection.as_ref()
        {
            let _ = connection.shutdown(std::net::Shutdown::Both);
        }
        let _ = self.notification_tx.try_send(());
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

/// A terminal command refused before it could take effect.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TerminalCommandRefusal {
    Busy,
    Stopped,
}

impl TerminalCommandRefusal {
    fn from_protocol_error(error: &ProtocolError) -> Option<Self> {
        let class = error.failure_class();
        match (class.reason, class.retry_advice()) {
            (ProtocolErrorCode::QueueFull, RetryAdvice::Retry) => Some(Self::Busy),
            // Completion can race admission. Keep the attachment to receive
            // the actual Completed event and retained history.
            (ProtocolErrorCode::TerminalInputWorkerClosed, RetryAdvice::Retry)
            | (ProtocolErrorCode::TerminalOutputCompleted, RetryAdvice::None) => {
                Some(Self::Stopped)
            }
            _ => None,
        }
    }
}

impl From<TerminalCommandRefusal> for TerminalSendError {
    fn from(refusal: TerminalCommandRefusal) -> Self {
        match refusal {
            TerminalCommandRefusal::Busy => Self::Full,
            TerminalCommandRefusal::Stopped => Self::Closed,
        }
    }
}

impl std::fmt::Display for TerminalCommandRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        TerminalSendError::from(*self).fmt(f)
    }
}

impl std::error::Error for TerminalCommandRefusal {}

/// The operations that go to the program as input and aren't typing: losing
/// one leaves nothing on its command line.
const MOUSE_INPUT: &str = "send terminal mouse input";
const KEY_RELEASE: &str = "release terminal key";
/// How long someone has stopped typing for before what they type next counts
/// as typed in sight of what arrived before it.
const TYPING_PAUSE: Duration = Duration::from_secs(1);

#[derive(Clone, Copy, PartialEq, Eq)]
enum InputRejectionReason {
    Refused(TerminalCommandRefusal),
    Coalesced,
}

impl InputRejectionReason {
    fn message(self) -> &'static str {
        match self {
            Self::Refused(TerminalCommandRefusal::Busy) => {
                "The terminal input queue is full; input was not accepted. Retry when output drains."
            }
            Self::Refused(TerminalCommandRefusal::Stopped) => {
                "The terminal is not accepting input; this input was not sent."
            }
            Self::Coalesced => "Terminal input was refused before it was sent.",
        }
    }
}

/// Locally correlated outcomes for requests to clear scrollback. Coalesce
/// repeated clears while the UI is busy, preserving any acceptance and the
/// latest refusal independently of the bounded terminal event inbox.
#[derive(Default)]
pub struct ScrollbackClearUpdates {
    pub accepted: bool,
    pub refusal: Option<TerminalCommandRefusal>,
}

/// What a worker named by the daemon is to a view.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SeenWorker {
    /// The one that has run the terminal all along, or the first.
    Same,
    /// The daemon that took over runs another program there.
    Replaced,
    /// One daemon named two, or none.
    Invalid,
}

struct HostedPublishedState {
    execution_instance: Mutex<Option<uuid::Uuid>>,
    /// Whether `execution_instance` is from an earlier turn of the daemon, and
    /// the present one has yet to say what runs there now.
    worker_unsaid: AtomicBool,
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
    activity: Mutex<Option<cagents::model::TerminalOutputActivity>>,
    agent_activity: Mutex<Option<cagents::agent::Activity>>,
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
    /// Whether input was refused and none has been taken since.
    input_was_rejected: AtomicBool,
    /// Whether input was taken after a refusal, for the UI to read once.
    input_resumed: AtomicBool,
    /// What was typed and accepted here, and that the terminal hasn't
    /// answered yet.
    typing_unanswered: AtomicUsize,
    /// Whether something typed may not have arrived, for the UI to read once.
    typing_lost: AtomicBool,
    /// Whether a paste was held back after lost typing, for the UI to read
    /// once.
    paste_held: AtomicBool,
    scrollback_clear: Mutex<ScrollbackClearUpdates>,
    output_observation: Mutex<OutputObservation>,
    visibility: AtomicU8,
    /// The daemon that last attached the terminal, or that is expected to.
    proof: Mutex<Option<HostSessionProof>>,
    /// The run of the daemon that `event_sequence` and `activity` were counted
    /// in.
    run: Mutex<Option<DaemonRun>>,
    attachment: Mutex<AttachmentState>,
    attachment_changed: Condvar,
    /// Why the daemon turned the latest connection away, if it did and said
    /// to try again. It is the reason to give once trying ends.
    refusal: Mutex<Option<String>>,
    /// Copies asked of the daemon whose text has not come. It accepts a copy
    /// before it sends the text, and doesn't send that again.
    copies_unanswered: Mutex<Vec<uuid::Uuid>>,
    wake: Arc<WakeCallback>,
}

impl HostedPublishedState {
    fn observe_worker(&self, instance: uuid::Uuid) -> SeenWorker {
        let mut current = self
            .execution_instance
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let replaced = current.is_some_and(|current| current != instance);
        if instance.is_nil() || replaced && !self.worker_unsaid.load(Ordering::Acquire) {
            return SeenWorker::Invalid;
        }
        *current = Some(instance);
        self.worker_unsaid.store(false, Ordering::Release);
        self.request_semantic_wake();
        if replaced {
            SeenWorker::Replaced
        } else {
            SeenWorker::Same
        }
    }

    fn new(
        expected_host: Option<HostSessionProof>,
        visible: bool,
        wake: Arc<WakeCallback>,
    ) -> Self {
        let (acknowledgement_tx, acknowledgement_rx) = crossbeam_channel::bounded(1);
        Self {
            execution_instance: Mutex::new(None),
            worker_unsaid: AtomicBool::new(false),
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
            input_was_rejected: AtomicBool::new(false),
            input_resumed: AtomicBool::new(false),
            typing_unanswered: AtomicUsize::new(0),
            typing_lost: AtomicBool::new(false),
            paste_held: AtomicBool::new(false),
            scrollback_clear: Mutex::default(),
            output_observation: Mutex::new(OutputObservation::default()),
            visibility: AtomicU8::new(Self::visibility_code(if visible {
                TerminalVisibility::Visible
            } else {
                TerminalVisibility::Hidden
            })),
            proof: Mutex::new(expected_host),
            run: Mutex::new(None),
            attachment: Mutex::new(AttachmentState::default()),
            attachment_changed: Condvar::new(),
            refusal: Mutex::new(None),
            copies_unanswered: Mutex::new(Vec::new()),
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

    fn activity(&self) -> Option<cagents::model::TerminalOutputActivity> {
        if !self.activity_current.load(Ordering::Acquire) {
            return None;
        }
        *self
            .activity
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    fn observe_activity(&self, observed: Option<cagents::model::TerminalOutputActivity>) {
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
        observed: Option<cagents::agent::Activity>,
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
        match crate::apply_snapshot(snapshot, Some(current.as_ref())) {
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
                    target: "cagents::terminal::hosted",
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

    fn publish_scrollback_clear(&self, result: Result<(), TerminalCommandRefusal>) {
        {
            let mut updates = self
                .scrollback_clear
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            match result {
                Ok(()) => updates.accepted = true,
                Err(refusal) => updates.refusal = Some(refusal),
            }
        }
        self.request_semantic_wake();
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
        self.input_was_rejected.store(true, Ordering::Release);
        self.input_resumed.store(false, Ordering::Release);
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

    /// The terminal took input. The first after a refusal says so, or a later
    /// one while the refusal itself still waits to be told.
    fn accept_input(&self) {
        if !self.input_was_rejected.load(Ordering::Acquire)
            || self
                .input_rejection
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .is_some()
        {
            return;
        }
        self.input_was_rejected.store(false, Ordering::Release);
        self.input_resumed.store(true, Ordering::Release);
        self.request_semantic_wake();
    }

    /// The terminal answered `count` things typed, or they were given up.
    fn typing_settled(&self, count: usize) {
        self.typing_unanswered.fetch_sub(count, Ordering::AcqRel);
    }

    /// `count` things typed were answered, and are to be answered once more.
    fn typing_reopened(&self, count: usize) {
        self.typing_unanswered.fetch_add(count, Ordering::AcqRel);
    }

    /// Something typed may not have arrived, which the UI must hear of even
    /// when its inbox is full.
    fn lose_typing(&self) {
        self.typing_lost.store(true, Ordering::Release);
        self.request_semantic_wake();
    }

    /// Keeps the daemon's own reason for a refusal that is tried again.
    fn refused(&self, message: &str) {
        *self.refusal.lock().unwrap_or_else(|p| p.into_inner()) = Some(message.to_owned());
    }

    /// The latest connection's refusal, which the next one starts without.
    fn take_refusal(&self) -> Option<String> {
        self.refusal
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
    }

    fn copy_answered(&self, request: uuid::Uuid) {
        self.copies_unanswered
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .retain(|unanswered| *unanswered != request);
    }

    /// Says that copies whose text the daemon still owed when the connection
    /// ended will not come. They are not asked for again unless the daemon said
    /// it hadn't taken them: it may be a while until the next one is there, and
    /// the clipboard may hold something newer by then.
    fn lose_copies(&self, events: &Sender<TerminalEvent>) {
        let lost = std::mem::take(
            &mut *self
                .copies_unanswered
                .lock()
                .unwrap_or_else(|p| p.into_inner()),
        );
        for request in lost {
            publish_event(
                events,
                self,
                TerminalEvent::ClipboardText {
                    request,
                    result: Err("the connection to the background service was lost".into()),
                },
            );
        }
    }

    /// A paste wasn't sent, as it followed lost typing too closely.
    fn hold_paste(&self) {
        self.paste_held.store(true, Ordering::Release);
        self.request_semantic_wake();
    }

    /// This handle can't reach the terminal again, so nothing typed that still
    /// waits for an answer will. Said before the failure that ends the handle,
    /// after which nobody listens to it.
    fn give_up(&self, message: String) {
        if self.typing_unanswered.load(Ordering::Acquire) > 0 {
            self.lose_typing();
        }
        self.fail_attachment(message);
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
        *self
            .proof
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(proof.clone());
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

    fn turn(&self) -> Option<DaemonTurn> {
        self.run
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_ref()
            .and_then(|run| run.turn)
    }

    fn knows_worker(&self) -> bool {
        self.execution_instance
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .is_some()
    }

    /// The only daemon to connect to, if it matters which. Once the terminal's
    /// worker is known, that tells whether another daemon hosts the same one.
    fn expected_host(&self) -> Option<HostSessionProof> {
        if self.knows_worker() {
            None
        } else {
            self.proof()
        }
    }

    /// Follows the terminal to the daemon that answered, in the run it answered
    /// in, or says that it isn't the one to go on with.
    ///
    /// A daemon that is started in place of another takes over its terminals,
    /// and can have a proof of its own. It is followed within a boot, which no
    /// terminal outlives, and when it names a later run: a position from
    /// another daemon's run of the same number would pass for one of its own.
    fn follow(&self, run: &DaemonRun) -> bool {
        if !run.proof.is_complete() {
            return false;
        }
        let known = self.knows_worker();
        if let Some(expected) = self.proof()
            && expected != run.proof
            && (!known || expected.boot_id != run.proof.boot_id)
        {
            return false;
        }
        let mut counted_in = self
            .run
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if counted_in.as_ref() == Some(run) {
            return true;
        }
        if let Some(earlier) = counted_in.as_ref()
            && earlier.proof != run.proof
            && !matches!(
                (earlier.turn, run.turn),
                (Some(earlier), Some(turn)) if turn > earlier
            )
        {
            return false;
        }
        *counted_in = Some(run.clone());
        drop(counted_in);
        self.proof
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get_or_insert_with(|| run.proof.clone());
        // It counts its events and activity anew, so nothing it says would be
        // news against an earlier one's counts.
        self.worker_unsaid.store(known, Ordering::Release);
        self.event_sequence.store(0, Ordering::Release);
        *self
            .activity
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = None;
        // It numbers pictures on from the last one acknowledged to it, and an
        // unseen view may have acknowledged none of those it has.
        self.acknowledged_generation
            .fetch_max(self.generation.load(Ordering::Acquire), Ordering::AcqRel);
        true
    }
}

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum QueuedCommandForTest {
    Scroll(TerminalScroll),
    Search {
        request: u64,
        query: String,
        case_sensitive: bool,
    },
}

#[derive(Clone, Debug)]
enum ClientCommand {
    Input(Vec<u8>),
    Paste(String, PasteOrigin),
    Key(KeyInput),
    Mouse(MouseInput),
    Focus(bool),
    Resize(TerminalSize),
    Scroll(TerminalScroll),
    SetTheme(
        cagents::terminal::TerminalTheme,
        cagents::terminal::TerminalMinimumContrast,
    ),
    ClearScrollback,
    CopySelection {
        request: uuid::Uuid,
        selection: cagents::terminal::SearchMatch,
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
            Self::Key(input) if input.action == KeyAction::Release => KEY_RELEASE,
            Self::Key(_) => "send terminal key",
            Self::Mouse(_) => MOUSE_INPUT,
            Self::Focus(_) => "set terminal focus",
            Self::Resize(_) => "resize terminal",
            Self::Scroll(_) => "scroll terminal",
            Self::SetTheme(..) => "set terminal theme",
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

    fn is_typed(&self) -> bool {
        match self {
            Self::Input(_) | Self::Paste(..) => true,
            Self::Key(input) => input.action != KeyAction::Release,
            _ => false,
        }
    }

    /// Whether it goes to the program, so that a refusal of it can mean that the
    /// program didn't get it and nothing more.
    fn is_input(&self) -> bool {
        matches!(
            self,
            Self::Input(_) | Self::Paste(..) | Self::Key(_) | Self::Mouse(_)
        )
    }

    /// The bytes of what was typed or pasted.
    fn weight(&self) -> usize {
        match self {
            Self::Input(bytes) => bytes.len(),
            Self::Paste(text, _) => text.len(),
            Self::Key(input) => input.text.as_ref().map_or(0, String::len),
            _ => 0,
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
            Self::SetTheme(theme, minimum_contrast) => ClientRequest::SetTheme {
                terminal_id,
                theme,
                minimum_contrast,
            },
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
    /// Returns whether `self` and `other` reference the exact same underlying
    /// hosted handle allocation without locking.
    #[cfg(feature = "ui")]
    pub(crate) fn same_handle(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }
    /// Attaches through the daemon at `socket`, which the caller has already
    /// proved ready; the worker's own connection is the attachment.
    pub fn connect_at(
        socket: impl Into<PathBuf>,
        terminal_id: TerminalId,
        expected_host: Option<HostSessionProof>,
        wake: impl Fn(TerminalWake) + Send + Sync + 'static,
    ) -> Result<Self, HostedTerminalStartError> {
        Self::start(
            socket.into(),
            terminal_id,
            ConnectionIntent::Attach,
            expected_host,
            Arc::new(wake),
        )
    }

    /// Reconnect to the worker authorized by device recovery, whose terminal
    /// ID can be reused even within the same daemon incarnation.
    pub fn connect_recovered_at(
        socket: impl Into<PathBuf>,
        terminal_id: TerminalId,
        expected_host: HostSessionProof,
        worker: uuid::Uuid,
        wake: impl Fn(TerminalWake) + Send + Sync + 'static,
    ) -> Result<Self, HostedTerminalStartError> {
        Self::start(
            socket.into(),
            terminal_id,
            ConnectionIntent::AttachRecovered { worker },
            Some(expected_host),
            Arc::new(wake),
        )
    }

    /// Follow the current terminal descriptor and live events from its cursor.
    pub fn observe_at(
        socket: impl Into<PathBuf>,
        terminal_id: TerminalId,
        expected_host: HostSessionProof,
        wake: impl Fn(TerminalWake) + Send + Sync + 'static,
    ) -> Result<Self, HostedTerminalStartError> {
        Self::start(
            socket.into(),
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
            socket.into(),
            terminal_id,
            ConnectionIntent::Spawn(Box::new(SpawnIntent {
                session,
                options,
                retry_source: None,
            })),
            expected_host,
            Arc::new(wake),
        )
    }

    /// A shared pane may be closed by another window while Retry plans its
    /// replacement. Carry the original pane through daemon spawn admission.
    pub fn retry_shared_at(
        socket: impl Into<PathBuf>,
        session: TerminalSession,
        options: impl Into<TerminalSpawnOptions>,
        expected_host: Option<HostSessionProof>,
        capture: cagents::workspace_model::views::CapturedTerminalSource,
        wake: impl Fn(TerminalWake) + Send + Sync + 'static,
    ) -> Result<Self, HostedTerminalStartError> {
        Self::start(
            socket.into(),
            session.id,
            ConnectionIntent::Spawn(Box::new(SpawnIntent {
                session,
                options: options.into(),
                retry_source: Some(capture),
            })),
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
        authority: cagents::agent_execution::Authority,
        wake: impl Fn(TerminalWake) + Send + Sync + 'static,
    ) -> Result<Self, HostedTerminalStartError> {
        let terminal_id = session.id;
        Self::start(
            socket.into(),
            terminal_id,
            ConnectionIntent::AuthorizedSpawn {
                spawn: Box::new(SpawnIntent {
                    session,
                    options: options.into(),
                    retry_source: None,
                }),
                authority,
            },
            expected_host,
            Arc::new(wake),
        )
    }

    fn start(
        socket: PathBuf,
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
            ConnectionIntent::Attach
            | ConnectionIntent::AttachRecovered { .. }
            | ConnectionIntent::Observe => true,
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
                client_loop(
                    &socket,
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

    /// Whether this handle currently holds a live attachment proof, without
    /// cloning [`HostSessionProof`] or an error string.
    pub fn has_current_attachment(&self) -> bool {
        if self.inner.stop.is_requested() {
            return false;
        }
        let attachment = self
            .inner
            .published
            .attachment
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        attachment.failure.is_none() && attachment.current_proof.is_some()
    }

    /// Whether the terminal is attached, or is still being looked for after its
    /// connection dropped. What is typed until this ends waits for it.
    pub fn attachment_expected(&self) -> bool {
        !self.inner.stop.is_requested()
            && self
                .inner
                .published
                .attachment
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .failure
                .is_none()
    }

    /// Whether something typed or pasted here waits for a daemon to take it, or
    /// to say that it did. Only this handle knows of it, so it's lost with it.
    pub fn typing_waiting(&self) -> bool {
        self.attachment_expected()
            && self
                .inner
                .published
                .typing_unanswered
                .load(Ordering::Acquire)
                > 0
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

    pub fn activity(&self) -> Option<cagents::model::TerminalOutputActivity> {
        self.inner.published.activity()
    }

    pub fn agent_activity(&self) -> Option<cagents::agent::Activity> {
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

    /// Whether the terminal took input since it last refused some. Read it
    /// after the events, which tell of the refusal.
    pub fn take_input_resumed(&self) -> bool {
        self.inner
            .published
            .input_resumed
            .swap(false, Ordering::AcqRel)
    }

    /// Whether something typed may not have reached the terminal, because its
    /// connection dropped. Read it after the events: it is known before the
    /// failure that ends this handle is told.
    pub fn take_typing_lost(&self) -> bool {
        self.inner
            .published
            .typing_lost
            .swap(false, Ordering::AcqRel)
    }

    /// Whether a paste wasn't sent because it followed lost typing without a
    /// pause. Someone who types on is told once, by
    /// [`Self::take_typing_lost`]; a paste is a whole that they expect to see.
    pub fn take_paste_held(&self) -> bool {
        self.inner
            .published
            .paste_held
            .swap(false, Ordering::AcqRel)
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
        if !self.has_current_attachment() {
            return Err(TerminalSendError::Closed);
        }
        self.try_command(ClientCommand::AcknowledgeConversation(read_at))
    }

    pub fn events(&self) -> Receiver<TerminalEvent> {
        self.inner.published.begin_event_drain();
        self.inner.events.clone()
    }

    pub fn take_scrollback_clear_updates(&self) -> ScrollbackClearUpdates {
        std::mem::take(
            &mut *self
                .inner
                .published
                .scrollback_clear
                .lock()
                .unwrap_or_else(|p| p.into_inner()),
        )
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

    pub fn scroll_prompts(&self, delta: isize) -> Result<(), TerminalSendError> {
        self.try_command(ClientCommand::Scroll(TerminalScroll::Prompts(delta as i64)))
    }

    pub fn scroll_to_row(&self, row: u64) -> Result<(), TerminalSendError> {
        self.try_command(ClientCommand::Scroll(TerminalScroll::Row(row)))
    }

    pub fn set_theme(
        &self,
        theme: cagents::terminal::TerminalTheme,
        minimum_contrast: cagents::terminal::TerminalMinimumContrast,
    ) -> Result<(), TerminalSendError> {
        self.try_command(ClientCommand::SetTheme(theme, minimum_contrast))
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
    pub fn clear_scrollback(&self) -> Result<(), TerminalCommandRefusal> {
        self.admit_command(ClientCommand::ClearScrollback)
    }
    pub fn copy_selection(
        &self,
        request: uuid::Uuid,
        selection: cagents::terminal::SearchMatch,
    ) -> Result<(), TerminalSendError> {
        self.try_command(ClientCommand::CopySelection { request, selection })
    }

    /// Tells the daemon this view is out of sight. A view already hidden says
    /// nothing: the daemon was told, or is when the connection next attaches.
    /// One whose hide was refused is still visible here, so it is tried again.
    pub fn hide(&self) -> Result<(), TerminalSendError> {
        if self.inner.published.desired_visibility() == TerminalVisibility::Hidden
            && !self.inner.stop.is_requested()
        {
            return Ok(());
        }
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

    /// Models a full command queue without starting a worker or generating I/O.
    /// Keep the returned receiver guard alive to distinguish Full from Closed.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn blocked_commands_for_test(terminal_id: TerminalId) -> (Self, impl FnOnce()) {
        let (commands, guard) = crossbeam_channel::bounded(0);
        (
            Self::without_worker_for_test(terminal_id, commands),
            move || drop(guard),
        )
    }

    /// Queues commands without a worker to take them. The closure returns the
    /// request and query of the next search queued.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn queued_searches_for_test(
        terminal_id: TerminalId,
    ) -> (Self, impl Fn() -> Option<(u64, String)>) {
        let (commands, queued) = crossbeam_channel::bounded(16);
        (
            Self::without_worker_for_test(terminal_id, commands),
            move || {
                queued.try_iter().find_map(|command| match command {
                    ClientCommand::Search { request, query, .. } => Some((request, query)),
                    _ => None,
                })
            },
        )
    }

    /// Queues commands without a worker to take them. The closure drains
    /// every scroll and search command queued since its last call.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn queued_commands_for_test(
        terminal_id: TerminalId,
    ) -> (Self, impl Fn() -> Vec<QueuedCommandForTest>) {
        let (commands, queued) = crossbeam_channel::bounded(64);
        (
            Self::without_worker_for_test(terminal_id, commands),
            move || {
                queued
                    .try_iter()
                    .filter_map(|command| match command {
                        ClientCommand::Scroll(scroll) => Some(QueuedCommandForTest::Scroll(scroll)),
                        ClientCommand::Search {
                            request,
                            query,
                            case_sensitive,
                        } => Some(QueuedCommandForTest::Search {
                            request,
                            query,
                            case_sensitive,
                        }),
                        _ => None,
                    })
                    .collect()
            },
        )
    }

    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn publish_snapshot_for_test(&self, snapshot: RenderSnapshot) {
        self.inner.published.publish(snapshot);
    }

    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn set_proof_for_test(&self, proof: HostSessionProof) {
        *self
            .inner
            .published
            .proof
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(proof.clone());
        self.inner.published.confirm_attachment(&proof);
    }

    #[cfg(any(test, feature = "test-support"))]
    fn without_worker_for_test(terminal_id: TerminalId, commands: Sender<ClientCommand>) -> Self {
        let (_, events) = crossbeam_channel::bounded(0);
        Self {
            inner: Arc::new(HostedHandleInner {
                terminal_id,
                commands,
                events,
                published: Arc::new(HostedPublishedState::new(None, true, Arc::new(|_| {}))),
                stop: Arc::new(WorkerStop::default()),
                worker: Mutex::new(None),
            }),
        }
    }

    /// A stopped surface with an authenticated receipt for reducer fixtures.
    /// Framed-socket tests exercise transport authentication separately.
    #[cfg(all(feature = "ui", any(test, feature = "test-support")))]
    pub(crate) fn set_worker_receipt_for_test(&self, owner: &HostSessionProof, worker: uuid::Uuid) {
        self.inner.stop.request();
        assert!(self.inner.published.follow(&owner.clone().into()));
        assert_eq!(
            self.inner.published.observe_worker(worker),
            SeenWorker::Same
        );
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
        let asked = Instant::now();
        let mut waited_for_daemon = asked;
        loop {
            match completed_rx.recv_timeout(HANDSHAKE_POLL_INTERVAL) {
                Ok(()) => return Ok(()),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return Err(TerminalSendError::Closed),
            }
            if !self.has_current_attachment() && asked.elapsed() < RECONNECT_TIMEOUT {
                // It waits for the next daemon along with everything else.
                waited_for_daemon = Instant::now();
            } else if waited_for_daemon.elapsed() >= ATTACHMENT_TIMEOUT {
                return Err(TerminalSendError::Closed);
            }
        }
    }

    fn try_command(&self, command: ClientCommand) -> Result<(), TerminalSendError> {
        self.admit_command(command).map_err(Into::into)
    }

    fn admit_command(&self, command: ClientCommand) -> Result<(), TerminalCommandRefusal> {
        if self.inner.stop.is_requested() {
            return Err(TerminalCommandRefusal::Stopped);
        }
        // Counted first: the worker may settle it before this returns.
        let typed = usize::from(command.is_typed());
        self.inner
            .published
            .typing_unanswered
            .fetch_add(typed, Ordering::AcqRel);
        self.inner.commands.try_send(command).map_err(|error| {
            self.inner.published.typing_settled(typed);
            match error {
                TrySendError::Full(_) => TerminalCommandRefusal::Busy,
                TrySendError::Disconnected(_) => TerminalCommandRefusal::Stopped,
            }
        })
    }
}

#[derive(Clone, Debug)]
enum ConnectionIntent {
    Attach,
    AttachRecovered {
        worker: uuid::Uuid,
    },
    Observe,
    Spawn(Box<SpawnIntent>),
    AuthorizedSpawn {
        spawn: Box<SpawnIntent>,
        authority: cagents::agent_execution::Authority,
    },
}

impl ConnectionIntent {
    fn requires_checked_attachment(&self) -> bool {
        matches!(
            self,
            Self::AttachRecovered { .. } | Self::AuthorizedSpawn { .. }
        )
    }
}

#[derive(Clone, Debug)]
struct SpawnIntent {
    session: TerminalSession,
    options: TerminalSpawnOptions,
    retry_source: Option<cagents::workspace_model::views::CapturedTerminalSource>,
}

impl SpawnIntent {
    fn matches_source(&self, current: &TerminalSession) -> bool {
        // Runtime continuity, transcript location and resume hints can evolve.
        current.same_terminal(&self.session)
    }

    fn request(&self, initially_visible: bool) -> ClientRequest {
        let mut options = self.options.clone();
        options.initially_visible = initially_visible;
        let session = self.session.clone();
        match &self.retry_source {
            Some(capture) => ClientRequest::SpawnTerminalRetry {
                capture: Box::new(capture.clone()),
                session,
                options,
            },
            None => ClientRequest::Spawn { session, options },
        }
    }
}

#[derive(Debug)]
enum PendingRequest {
    Attach,
    AttachOrSpawn,
    Spawn,
    Snapshot,
    Acknowledge,
    /// Gives a new connection something of the view the last one had.
    View(&'static str),
    /// Kept whole until the daemon answers. One that leaves says that it has
    /// not taken what it hasn't answered, which then goes to the next.
    Command(ClientCommand),
    /// Refused because the daemon is ending or not yet up, so nothing was done.
    TurnedAway(ClientCommand),
    /// Asks what the daemon knows of what was typed here.
    Meet,
    /// What the [`Typist`] keeps under this number.
    Typed(u64),
    /// What it keeps, and sends again, since it was turned away.
    TypedAway,
    /// Input that was turned away, and of which a later part was then taken:
    /// it can't get to its place any more.
    Overtaken(ClientCommand),
}

impl PendingRequest {
    fn is_typed(&self) -> bool {
        match self {
            Self::Command(command) | Self::TurnedAway(command) | Self::Overtaken(command) => {
                command.is_typed()
            }
            _ => false,
        }
    }

    /// Whether what became of it depends on what the daemon still says.
    fn is_open(&self) -> bool {
        matches!(self, Self::Command(_) | Self::Typed(_))
    }
}

/// The daemon took the input that went out as `taken`, though it turned away
/// some that went before.
fn overtake(pending: &mut BTreeMap<u64, PendingRequest>, taken: u64) {
    for (_, sent) in pending.range_mut(..taken) {
        if let PendingRequest::TurnedAway(command) = sent
            && command.is_input()
        {
            *sent = PendingRequest::Overtaken(command.clone());
        }
    }
}

/// Whether a daemon refused before it did anything because it is ending, or has
/// yet to finish taking over: the same goes to the next daemon, or to this one
/// a moment later.
fn is_turned_away(error: &ProtocolError) -> bool {
    error.failure_class().reason == ProtocolErrorCode::DaemonShutdownCommitted
        || error.retryable
            && error.code == ProtocolErrorCode::TerminalUnavailable
            && (cagents::control::is_daemon_stopping(error.code, &error.message)
                || error.message == DAEMON_TAKING_OVER)
}

/// What a connection that ended still owed an answer to.
struct Unanswered {
    /// What the daemon hadn't taken, in the order it was sent.
    untaken: Vec<ClientCommand>,
    /// How many things typed may or may not have arrived.
    lost_typing: usize,
}

impl Unanswered {
    /// Nothing typed is sent again unless it is known not to have arrived, nor
    /// is any input once something typed may be missing: half a command could
    /// run, or one twice.
    fn new(mut pending: BTreeMap<u64, PendingRequest>, daemon_left: bool) -> Self {
        // The typist sends again what it keeps, and before the rest. Where the
        // mouse was before that says nothing any more.
        let last = pending.iter().rev().find_map(|(id, sent)| {
            matches!(sent, PendingRequest::Typed(_) | PendingRequest::TypedAway).then_some(*id)
        });
        if let Some(last) = last {
            pending.retain(|id, sent| {
                let moved = matches!(
                    sent,
                    PendingRequest::Command(ClientCommand::Mouse(_))
                        | PendingRequest::TurnedAway(ClientCommand::Mouse(_))
                );
                *id > last || !moved
            });
        }
        let may_be_missing = |sent: &PendingRequest| match sent {
            PendingRequest::Command(command) => !daemon_left && command.is_typed(),
            PendingRequest::Overtaken(command) => command.is_typed(),
            _ => false,
        };
        let lost = pending.values().any(may_be_missing);
        let lost_typing = if lost {
            pending.values().filter(|sent| sent.is_typed()).count()
        } else {
            0
        };
        let untaken = pending.into_values().filter_map(|sent| match sent {
            PendingRequest::Command(command) if daemon_left => Some(command),
            PendingRequest::TurnedAway(command) => Some(command),
            _ => None,
        });
        Self {
            untaken: untaken
                .filter(|command| !(lost && command.is_input()))
                .collect(),
            lost_typing,
        }
    }
}

impl Account {
    /// Tells the view, and has what no daemon took go out next.
    fn close(
        self,
        published: &HostedPublishedState,
        outbox: &mut Outbox,
        typing_held: &mut Option<Instant>,
    ) -> Result<(), Stopped> {
        let waited = if self.replaced {
            outbox.forget_input()?
        } else {
            0
        };
        published.typing_reopened(self.reopened);
        published.typing_settled(self.settled + waited);
        if self.lost || waited > 0 {
            published.lose_typing();
            *typing_held = Some(Instant::now());
        }
        outbox.precede(self.untaken);
        Ok(())
    }
}

/// How what is typed goes to the daemon behind a connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Carriage {
    /// The terminal is still to be attached, or the daemon to say what it has.
    /// Nothing goes out before, as it could overtake what has to come first.
    Unknown,
    /// As requests like any other, to a daemon that doesn't record them.
    Plain,
    /// By the [`Typist`].
    Numbered,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ConnectionEnd {
    Retry,
    /// The daemon said that it leaves; see [`Leaving`].
    Left,
    Stop,
}

#[derive(Debug)]
enum ServerRead {
    Envelope(Box<ServerEnvelope>),
    /// The answer to a named request.
    Named(Box<NamedEnvelope>),
    Leaving,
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
    /// Set once this connection takes nothing more, and until when it is still
    /// read. A write can fail because the daemon is gone while its last answers
    /// wait to be read, and what they answer must not be sent again.
    finishing: Option<Instant>,
}

impl ConnectionIo {
    fn new(writer: UnixStream, terminal_id: TerminalId, protocol: u16) -> io::Result<Self> {
        writer.set_read_timeout(None)?;
        let mut reader_stream = writer.try_clone()?;
        let (incoming_tx, incoming_rx) = crossbeam_channel::bounded(EVENT_CAPACITY);
        let reader = thread::Builder::new()
            .name(format!("hosted-terminal-reader-{terminal_id}"))
            .spawn(move || {
                let mut codec = FrameCodec::new(MAX_FRAME_BYTES);
                codec.speak(protocol);
                loop {
                    let frame =
                        codec.read_decoding(&mut reader_stream, Frame::<ServerEnvelope>::decode);
                    let message = match frame {
                        Ok(Some(Frame::Baseline(envelope))) => {
                            ServerRead::Envelope(Box::new(envelope))
                        }
                        Ok(Some(Frame::Named(frame))) if Leaving::is_said_by(&frame) => {
                            ServerRead::Leaving
                        }
                        // Said to clients that know the name.
                        Ok(Some(Frame::Named(frame))) if frame.request_id == 0 => continue,
                        Ok(Some(Frame::Named(frame))) => ServerRead::Named(Box::new(frame)),
                        Ok(None) | Err(_) => ServerRead::Closed,
                    };
                    let last = matches!(message, ServerRead::Leaving | ServerRead::Closed);
                    if incoming_tx.send(message).is_err() || last {
                        return;
                    }
                }
            })?;
        let mut codec = FrameCodec::new(MAX_FRAME_BYTES);
        codec.speak(protocol);
        Ok(Self {
            writer,
            codec,
            incoming: Some(incoming_rx),
            reader: Some(reader),
            finishing: None,
        })
    }

    /// Sends nothing more, and reads what the daemon still has to say.
    fn finish(&mut self) {
        self.finishing
            .get_or_insert_with(|| Instant::now() + LAST_WORDS_TIMEOUT);
    }

    /// Sends `request` unless the connection takes nothing more, which it turns
    /// out to when this fails. The answer goes to `kind` in `pending`.
    fn send(
        &mut self,
        proof: &HostSessionProof,
        next_request_id: &mut u64,
        pending: &mut BTreeMap<u64, PendingRequest>,
        kind: PendingRequest,
        request: ClientRequest,
    ) {
        let paste = match &request {
            ClientRequest::Paste {
                terminal_id,
                text,
                origin,
            } => Some((*terminal_id, text.len(), *origin)),
            _ => None,
        };
        self.write(
            next_request_id,
            pending,
            kind,
            paste,
            |codec, stream, request_id| {
                codec.write(
                    stream,
                    &ClientEnvelope {
                        version: codec.protocol(),
                        request_id,
                        proof: Some(proof.clone()),
                        request,
                    },
                )
            },
        );
    }

    /// [`Self::send`] for what the [`Typist`] says.
    fn send_typing(
        &mut self,
        proof: &HostSessionProof,
        next_request_id: &mut u64,
        pending: &mut BTreeMap<u64, PendingRequest>,
        kind: PendingRequest,
        typing: Typing,
    ) {
        let paste = match &typing.input {
            Some(NumberedInput {
                input: TypedInput::Paste { text, origin },
                ..
            }) => Some((typing.terminal, text.len(), *origin)),
            _ => None,
        };
        self.write(
            next_request_id,
            pending,
            kind,
            paste,
            |codec, stream, request_id| {
                let frame = NamedEnvelope::new(
                    codec.protocol(),
                    request_id,
                    proof.clone(),
                    Typing::CAPABILITY,
                    typing,
                )?;
                codec.write(stream, &frame.wire())
            },
        );
    }

    fn write(
        &mut self,
        next_request_id: &mut u64,
        pending: &mut BTreeMap<u64, PendingRequest>,
        kind: PendingRequest,
        paste: Option<(TerminalId, usize, PasteOrigin)>,
        frame: impl FnOnce(&mut FrameCodec, &mut UnixStream, u64) -> Result<(), FrameError>,
    ) {
        if self.finishing.is_some() {
            return;
        }
        let request_id = *next_request_id;
        *next_request_id = (*next_request_id).wrapping_add(1).max(2);
        let log = |outcome: &str| {
            if let Some((terminal_id, bytes, origin)) = paste {
                let origin = match origin {
                    PasteOrigin::Clipboard => "clipboard",
                    PasteOrigin::Drop => "drop",
                };
                tracing::debug!(target: "cagents::terminal_input", %terminal_id, request_id,
                    stage = "rpc_write", origin, bytes, outcome);
            }
        };
        log("started");
        let result = frame(&mut self.codec, &mut self.writer, request_id);
        log(if result.is_ok() { "written" } else { "failed" });
        // Some of it may have been written even so.
        pending.insert(request_id, kind);
        if result.is_err() {
            self.finish();
        }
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
    Named(Box<NamedEnvelope>),
    CommandsClosed,
    /// The daemon said its last word on this connection.
    ServerLeaving,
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

/// [`wait_for_server_or_stop`] for a connection that takes nothing more, which
/// counts as closed at `until`.
fn wait_for_last_words(
    stop: &WorkerStop,
    incoming: &Receiver<ServerRead>,
    until: Instant,
) -> ClientWork {
    crossbeam_channel::select_biased! {
        recv(stop.notification()) -> _ => ClientWork::Stop,
        recv(incoming) -> message => server_work(message),
        recv(crossbeam_channel::at(until)) -> _ => ClientWork::ServerClosed,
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
        Ok(ServerRead::Named(frame)) => ClientWork::Named(frame),
        Ok(ServerRead::Leaving) => ClientWork::ServerLeaving,
        Ok(ServerRead::Closed) | Err(_) => ClientWork::ServerClosed,
    }
}

/// How long, and how often, a view without a daemon reaches for the next one.
struct Reconnect {
    /// When the last daemon that served the view was gone.
    since: Option<Instant>,
    patience: Duration,
    delay: Duration,
}

impl Reconnect {
    fn new() -> Self {
        Self {
            since: None,
            patience: ATTACHMENT_TIMEOUT,
            delay: INITIAL_RECONNECT_DELAY,
        }
    }

    /// There is a terminal, which the next daemon has to take over.
    fn attached(&mut self) {
        self.patience = RECONNECT_TIMEOUT;
    }

    /// The daemon did something for the view. That it attached the terminal
    /// doesn't show as much, nor does anything it answers after it refused
    /// something: one that is still taking over lets the view look at the
    /// terminal, and do nothing to it.
    fn served(&mut self) {
        self.since = None;
        self.delay = INITIAL_RECONNECT_DELAY;
    }

    fn is_exhausted(&mut self) -> bool {
        self.since.get_or_insert_with(Instant::now).elapsed() >= self.patience
    }

    /// The pause before the next attempt, which grows up to `longest`.
    fn pause(&mut self, longest: Duration) -> Duration {
        let pause = self.delay;
        self.delay = (pause * 2).min(longest);
        pause
    }
}

struct ConnectionContext<'a> {
    socket: &'a Path,
    terminal_id: TerminalId,
    intent: &'a ConnectionIntent,
    events: &'a Sender<TerminalEvent>,
    published: &'a HostedPublishedState,
    stop: &'a WorkerStop,
}

fn client_loop(
    socket: &Path,
    terminal_id: TerminalId,
    intent: ConnectionIntent,
    commands: Receiver<ClientCommand>,
    events: Sender<TerminalEvent>,
    published: Arc<HostedPublishedState>,
    stop: Arc<WorkerStop>,
) {
    let max_reconnect_delay = if cagents::device::is_bridge_socket(socket) {
        MAX_DEVICE_RECONNECT_DELAY
    } else {
        MAX_RECONNECT_DELAY
    };
    let mut reconnect = Reconnect::new();
    let mut pending = BTreeMap::new();
    let mut outbox = Outbox::new(commands);
    let mut typist = Typist::new();
    // Something typed may not have arrived, and what followed it was held
    // back, last at this time. The rest of a command must not run without its
    // beginning, so typing goes on only after a pause.
    let mut typing_held = None;
    let mut verified_device_identity = false;
    let connection = ConnectionContext {
        socket,
        terminal_id,
        intent: &intent,
        events: &events,
        published: &published,
        stop: &stop,
    };
    // What its agent did last stands until the terminal is given up, as the
    // next connection says a moment later what it does now.
    let forget_activity = || {
        published.invalidate_activity();
        let _ = published.observe_agent_activity(&events, None);
    };
    loop {
        published.expire_retained(Instant::now());
        if stop.is_requested() {
            break;
        }
        let end = serve_connection(
            &connection,
            &mut outbox,
            &mut typist,
            &mut pending,
            &mut typing_held,
            &mut verified_device_identity,
            &mut reconnect,
        );
        let left = end == ConnectionEnd::Left;
        typist.disconnected(left);
        // What isn't asked of the next daemon is dropped now: a caller waiting
        // on one of these learns that way.
        let Unanswered {
            untaken,
            lost_typing,
        } = Unanswered::new(std::mem::take(&mut pending), left);
        match end {
            ConnectionEnd::Stop => break,
            ConnectionEnd::Retry | ConnectionEnd::Left => {
                for command in &untaken {
                    if let ClientCommand::CopySelection { request, .. } = command {
                        // It is asked for again, so it isn't lost.
                        published.copy_answered(*request);
                    }
                }
                published.lose_copies(&events);
                if lost_typing > 0 {
                    published.typing_settled(lost_typing);
                    published.lose_typing();
                    typing_held = Some(Instant::now());
                }
                if outbox.left(untaken) == Err(Stopped) {
                    break;
                }
                if reconnect.is_exhausted() {
                    forget_activity();
                    let reason = published.take_refusal().unwrap_or_else(|| {
                        "daemon connection was lost; rediscovery is required before this terminal can continue".to_owned()
                    });
                    reject_handshake(
                        &events,
                        &published,
                        &stop,
                        ProtocolError::new(ProtocolErrorCode::InvalidRequest, reason, false),
                    );
                    break;
                }
            }
        }

        let pause = reconnect.pause(max_reconnect_delay);
        if wait_before_reconnect(&stop, &mut outbox, pause) == ConnectionEnd::Stop {
            break;
        }
    }
    forget_activity();
    if !stop.is_requested() && published.typing_unanswered.load(Ordering::Acquire) > 0 {
        // Typed while the failure itself waited to be told.
        published.lose_typing();
    }
    // Fence command submission before dropping the semantic sender. Argument
    // destruction otherwise disconnects `events` before `commands`, briefly
    // accepting input after consumers already observed permanent termination.
    stop.request();
    published.retained.store(None);
    published.fail_attachment("hosted terminal connection stopped".to_owned());
}

/// Waits, while what the view asks for is kept for the next connection.
fn wait_before_reconnect(
    stop: &WorkerStop,
    outbox: &mut Outbox,
    reconnect_delay: Duration,
) -> ConnectionEnd {
    let reconnect = crossbeam_channel::after(reconnect_delay);
    loop {
        if stop.is_requested() || outbox.keep_arrived() == Err(Stopped) {
            return ConnectionEnd::Stop;
        }
        let full = crossbeam_channel::never();
        let arriving = if outbox.has_room() {
            outbox.arriving()
        } else {
            &full
        };
        crossbeam_channel::select_biased! {
            recv(stop.notification()) -> _ => return ConnectionEnd::Stop,
            recv(reconnect) -> _ => return ConnectionEnd::Retry,
            recv(arriving) -> command => match command {
                Ok(command) => if outbox.keep(command) == Err(Stopped) {
                    return ConnectionEnd::Stop;
                },
                Err(_) => return ConnectionEnd::Stop,
            },
        }
    }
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

fn checked_attachment(
    context: &ConnectionContext<'_>,
    outbox: &mut Outbox,
    (stream, codec): (&mut UnixStream, &mut FrameCodec),
    deadline: Instant,
    proof: &HostSessionProof,
    request_id: u64,
    request: AttachCheckedTerminal,
) -> Result<TerminalDescriptor, ConnectionEnd> {
    let ConnectionContext {
        events,
        published,
        stop,
        ..
    } = context;
    let invalid = |message| {
        reject_handshake(
            events,
            published,
            stop,
            ProtocolError::new(ProtocolErrorCode::InvalidRequest, message, false),
        )
    };
    let terminal_id = request.terminal_id;
    let worker = request.worker;
    let frame = NamedEnvelope::new(
        codec.protocol(),
        request_id,
        proof.clone(),
        AttachCheckedTerminal::CAPABILITY,
        request,
    )
    .map_err(|_| ConnectionEnd::Retry)?;
    codec
        .write(&mut DeadlineWriter::new(stream, deadline), &frame.wire())
        .map_err(|_| ConnectionEnd::Retry)?;
    let response = loop {
        if stop.is_requested() {
            return Err(ConnectionEnd::Stop);
        }
        if Instant::now() >= deadline {
            return Err(ConnectionEnd::Retry);
        }
        let result = codec.read_decoding(
            &mut DeadlineReader::new(stream, deadline).with_poll_interval(HANDSHAKE_POLL_INTERVAL),
            Frame::<ServerEnvelope>::decode,
        );
        match result {
            Ok(Some(Frame::Named(frame))) if Leaving::is_said_by(&frame) => {
                return Err(ConnectionEnd::Retry);
            }
            Ok(Some(response)) => break response,
            Err(FrameError::Io(error)) if is_timeout(&error) => {
                if outbox.keep_arrived() == Err(Stopped) {
                    return Err(ConnectionEnd::Stop);
                }
            }
            _ => return Err(ConnectionEnd::Retry),
        }
    };
    let (version, peer, correlation) = match &response {
        Frame::Named(reply) => (reply.version, &reply.proof, Some(reply.request_id)),
        Frame::Baseline(reply) => (reply.version, &reply.proof, reply.request_id),
    };
    if version != codec.protocol() || peer != proof {
        return Err(reject_handshake(
            events,
            published,
            stop,
            ProtocolError::new(
                ProtocolErrorCode::ProofMismatch,
                "Checked attachment returned a different terminal service proof",
                false,
            ),
        ));
    }
    match response {
        Frame::Baseline(ServerEnvelope {
            request_id: None,
            message: ServerMessage::HostShuttingDown,
            ..
        }) => Err(ConnectionEnd::Retry),
        Frame::Baseline(ServerEnvelope {
            message: ServerMessage::Error(error),
            ..
        }) if correlation.is_none() || correlation == Some(request_id) => {
            if error.retryable && error.code != ProtocolErrorCode::ProofMismatch {
                // No worker was confirmed. A failure event could reach the
                // pane after this transport retry has already attached it.
                published.refused(&error.message);
                Err(ConnectionEnd::Retry)
            } else {
                Err(reject_handshake(events, published, stop, error))
            }
        }
        _ if correlation != Some(request_id) => {
            Err(invalid("Checked attachment returned an uncorrelated reply"))
        }
        Frame::Named(reply) if reply.capability() == Some(AttachCheckedTerminal::CAPABILITY) => {
            let reply = reply
                .decode_payload::<AttachCheckedTerminalReply>()
                .map_err(|_| invalid("Invalid checked terminal attachment reply"))?;
            if reply.terminal.session.id != terminal_id
                || reply.worker != worker
                || published.observe_worker(worker) != SeenWorker::Same
            {
                return Err(reject_handshake(
                    events,
                    published,
                    stop,
                    ProtocolError::new(
                        ProtocolErrorCode::ProofMismatch,
                        "The recovered terminal worker changed",
                        false,
                    ),
                ));
            }
            Ok(reply.terminal)
        }
        _ => Err(invalid("Unexpected checked terminal attachment reply")),
    }
}

fn publish_attached_terminal(
    published: &HostedPublishedState,
    events: &Sender<TerminalEvent>,
    proof: &HostSessionProof,
    terminal: TerminalDescriptor,
    observe: bool,
) -> bool {
    if observe {
        published
            .event_sequence
            .fetch_max(terminal.event_sequence, Ordering::AcqRel);
    }
    published.observe_activity(terminal.activity);
    if published
        .observe_agent_activity(events, terminal.agent_activity)
        .is_err()
        || events
            .try_send(TerminalEvent::ResumeHintChanged(
                terminal.session.resume_hint,
            ))
            .is_err()
    {
        return false;
    }
    published.request_semantic_wake();
    published.confirm_attachment(proof);
    true
}

fn serve_connection(
    context: &ConnectionContext<'_>,
    outbox: &mut Outbox,
    typist: &mut Typist,
    pending: &mut BTreeMap<u64, PendingRequest>,
    typing_held: &mut Option<Instant>,
    verified_device_identity: &mut bool,
    reconnect: &mut Reconnect,
) -> ConnectionEnd {
    let ConnectionContext {
        socket,
        terminal_id,
        intent,
        events,
        published,
        stop,
    } = context;
    let terminal_id = *terminal_id;
    published.clear_current_attachment();
    published.take_refusal();
    let connected_at = Instant::now();
    // Retire currentness on every EOF, retry, stop, or unwind before the next
    // connection can authenticate. The remembered proof remains unchanged.
    let _attachment = CurrentAttachment(published);
    if intent.requires_checked_attachment() {
        published
            .attachment
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .confirmed = false;
    }
    if stop.is_requested() {
        return ConnectionEnd::Stop;
    }
    let handshake_deadline = connected_at + ATTACHMENT_TIMEOUT;
    let mut stream = match connect_until(socket, handshake_deadline, || stop.is_requested()) {
        Ok(stream) => stream,
        Err(_) if stop.is_requested() => return ConnectionEnd::Stop,
        Err(_) => return ConnectionEnd::Retry,
    };
    let _connection = match stop.register_connection(&stream) {
        Ok(registration) => registration,
        Err(_) => return ConnectionEnd::Retry,
    };
    #[cfg(feature = "ui")]
    let health_request = cagents::daemon_health::begin();
    let remote = cagents::device::remote_handshake(&stream);
    if let Some(Err(error)) = remote.as_ref().map(|remote| remote.admit()) {
        return reject_handshake(
            events,
            published,
            stop,
            ProtocolError::new(
                ProtocolErrorCode::PermissionDenied,
                error.to_string(),
                false,
            ),
        );
    }
    let expected_host = published.expected_host();
    let (expected_device, defer_resume) = match remote.as_ref() {
        Some(remote) if !*verified_device_identity => match remote.refresh_expected_id() {
            Ok(Some(id)) => (Some(id), true),
            Ok(None) => (None, false),
            // Keep resume behind identity verification if configuration cannot
            // prove the profile is still unbound; `remote.verify` reports the
            // configuration error on Connected without preparing a resume.
            Err(_) => (None, true),
        },
        Some(remote) => (remote.expected_id(), false),
        None => (None, false),
    };
    let connect_id = 1;
    // Checked attachments confirm after their source check; initial
    // attachments on a bound device verify identity first so a
    // pre-identity daemon cannot prepare a resume before refusal.
    let resume = if intent.requires_checked_attachment() || defer_resume {
        Vec::new()
    } else {
        vec![ResumeCursor {
            terminal_id,
            generation: published.snapshot_cursor(),
            event_sequence: published.event_sequence.load(Ordering::Acquire),
        }]
    };
    let mut offer = Capabilities::only(Capability::DaemonLeaving);
    if !matches!(intent, ConnectionIntent::Observe) {
        offer = offer.with(Typing::CAPABILITY);
    }
    if matches!(intent, ConnectionIntent::AttachRecovered { .. }) {
        offer = offer.with(AttachCheckedTerminal::CAPABILITY);
    }
    if remote.is_some() {
        offer = offer.with(Capability::DeviceIdentity);
    }
    // Sent whatever is offered: only an answer to it names the daemon's turn.
    let offer = Trailer {
        capabilities: offer,
        device_id: expected_device,
        turn: published.turn(),
    };
    let greet = |stream: &mut UnixStream, codec: &mut FrameCodec| {
        let connect = ClientEnvelope {
            version: codec.protocol(),
            request_id: connect_id,
            proof: None,
            request: ClientRequest::Connect {
                expected_host: expected_host.clone(),
                resume: resume.clone(),
            },
        };
        codec.write(
            &mut DeadlineWriter::new(stream, handshake_deadline),
            &offer.with_frame(connect),
        )
    };
    // Keep partially received frames across the short polling timeout. A
    // timeout can interrupt either the length prefix or its payload.
    let mut handshake_codec = FrameCodec::new(MAX_FRAME_BYTES);
    if greet(&mut stream, &mut handshake_codec).is_err() {
        return ConnectionEnd::Retry;
    }

    let (proof, mut attached, negotiated) = loop {
        published.expire_retained(Instant::now());
        if stop.is_requested() {
            return ConnectionEnd::Stop;
        }
        if Instant::now() >= handshake_deadline {
            return ConnectionEnd::Retry;
        }
        let Hello {
            envelope,
            capabilities,
            device_id,
            turn,
        } = match handshake_codec.read_decoding(
            &mut DeadlineReader::new(&mut stream, handshake_deadline)
                .with_poll_interval(HANDSHAKE_POLL_INTERVAL),
            Hello::decode_answer,
        ) {
            Ok(Some(envelope)) => envelope,
            Ok(None) => return ConnectionEnd::Retry,
            Err(FrameError::Io(error)) if is_timeout(&error) => {
                if outbox.keep_arrived() == Err(Stopped) {
                    return ConnectionEnd::Stop;
                }
                continue;
            }
            Err(error) => {
                // The codec changed with the protocol version, so a frame from
                // a daemon of another version is undecodable rather than merely
                // unexpected. Without this the client retries forever against a
                // mismatched daemon with nothing in the log to explain it.
                tracing::warn!(
                    target: "cagents::terminal::hosted",
                    %error,
                    expected_version = PROTOCOL_VERSION,
                    "could not decode a daemon frame; the daemon may speak another protocol version"
                );
                return ConnectionEnd::Retry;
            }
        };
        match Greeting::of(&envelope, handshake_codec.protocol(), connect_id) {
            Greeting::Answered(protocol) => handshake_codec.speak(protocol),
            Greeting::Again(protocol) => {
                handshake_codec.speak(protocol);
                if greet(&mut stream, &mut handshake_codec).is_err() {
                    return ConnectionEnd::Retry;
                }
                continue;
            }
        }
        // A capacity refusal can arrive before the daemon reads Connect.
        if envelope.version == handshake_codec.protocol()
            && envelope.request_id.is_none()
            && let ServerMessage::Error(error) = envelope.message
        {
            return reject_handshake(events, published, stop, error);
        }
        let error = match validate_handshake(&envelope, handshake_codec.protocol(), connect_id) {
            Ok(proof) => {
                let identity = remote.as_ref().map_or(Ok(()), |remote| {
                    capabilities.as_ref().map_err(ToString::to_string)?;
                    remote.verify(device_id).map_err(|error| error.to_string())
                });
                if let Err(message) = identity {
                    Some(ProtocolError::new(
                        ProtocolErrorCode::PermissionDenied,
                        message,
                        false,
                    ))
                } else if published.follow(&DaemonRun {
                    proof: proof.clone(),
                    turn,
                }) {
                    if remote.is_some() && device_id.is_some() {
                        *verified_device_identity = true;
                    }
                    None
                } else {
                    Some(ProtocolError::new(
                        ProtocolErrorCode::ProofMismatch,
                        "the daemon returned a different or incomplete session proof",
                        false,
                    ))
                }
            }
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
                cagents::daemon_health::incompatible(socket, actual, health_request);
                cagents::diagnostics::record(cagents::diagnostics::Event::ProtocolMismatch);
                tracing::warn!(
                    target: "cagents::terminal::hosted",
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
            } => {
                if intent.requires_checked_attachment() && !resumed.is_empty() {
                    return reject_handshake(
                        events,
                        published,
                        stop,
                        ProtocolError::new(
                            ProtocolErrorCode::InvalidRequest,
                            "Daemon resumed a terminal before its source was checked",
                            false,
                        ),
                    );
                }
                if defer_resume && !resumed.is_empty() {
                    return reject_handshake(
                        events,
                        published,
                        stop,
                        ProtocolError::new(
                            ProtocolErrorCode::InvalidRequest,
                            "Daemon resumed a terminal before its device identity was verified",
                            false,
                        ),
                    );
                }
                let attached = resumed
                    .iter()
                    .any(|terminal| terminal.session.id == terminal_id && terminal.attached);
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
                    reconnect.attached();
                }
                #[cfg(feature = "ui")]
                cagents::daemon_health::frame(&stream, None, health_request);
                break (proof, attached, capabilities);
            }
            _ => unreachable!("validated Connect reply"),
        }
    };

    let negotiated = negotiated.ok().flatten().unwrap_or_default();
    let mut next_request_id = connect_id + 1;
    if let ConnectionIntent::AttachRecovered { worker } = intent {
        if !negotiated.contains(AttachCheckedTerminal::CAPABILITY) {
            return reject_handshake(
                events,
                published,
                stop,
                ProtocolError::new(
                    ProtocolErrorCode::InvalidRequest,
                    "Update cagents on the selected device to reconnect this saved terminal",
                    false,
                ),
            );
        }
        let request = AttachCheckedTerminal {
            terminal_id,
            worker: *worker,
            after_generation: published.snapshot_cursor(),
            after_event_sequence: published.event_sequence.load(Ordering::Acquire),
        };
        let terminal = match checked_attachment(
            context,
            outbox,
            (&mut stream, &mut handshake_codec),
            handshake_deadline,
            &proof,
            next_request_id,
            request,
        ) {
            Ok(terminal) => terminal,
            Err(end) => return end,
        };
        next_request_id += 1;
        if !publish_attached_terminal(published, events, &proof, terminal, false) {
            return ConnectionEnd::Retry;
        }
        attached = true;
        reconnect.attached();
    }
    let mut authorized_existing = false;
    if let ConnectionIntent::AuthorizedSpawn { spawn, authority } = intent {
        // Send none of the queued commands until both replies are authenticated,
        // correlated, and pinned to this connection's exact host proof.
        let mut exchange = |request| -> Result<ServerResponse, ConnectionEnd> {
            let request_id = next_request_id;
            next_request_id += 1;
            let sent = handshake_codec.write(
                &mut DeadlineWriter::new(&mut stream, handshake_deadline),
                &ClientEnvelope {
                    version: handshake_codec.protocol(),
                    request_id,
                    proof: Some(proof.clone()),
                    request,
                },
            );
            if sent.is_err() {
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
                    Err(FrameError::Io(error)) if is_timeout(&error) => {
                        if outbox.keep_arrived() == Err(Stopped) {
                            return Err(ConnectionEnd::Stop);
                        }
                        continue;
                    }
                    Err(_) => return Err(ConnectionEnd::Retry),
                };
                if envelope.version != handshake_codec.protocol() || envelope.proof != proof {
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
                }) if cagents::terminal::ipc::page_follows(after, &terminals, complete) => {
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

    if cagents::descriptor::set_write_timeout_or_hangup(&stream, Some(ATTACHMENT_TIMEOUT)).is_err()
    {
        return ConnectionEnd::Retry;
    }
    let mut connection = match ConnectionIo::new(stream, terminal_id, handshake_codec.protocol()) {
        Ok(connection) => connection,
        Err(_) => return ConnectionEnd::Retry,
    };
    // This inner guard is dropped before ConnectionIo, whose destructor joins
    // its reader. EOF/retry must retire currentness before that join can wait.
    let _connected_attachment = CurrentAttachment(published);

    let mut snapshot_pending = false;
    let mut last_acknowledgement = 0;

    if stop.is_requested() {
        published.clear_current_attachment();
        connection.close();
        return ConnectionEnd::Stop;
    }

    let mut awaiting_spawn_probe = false;
    if !attached {
        let (kind, request) = match intent {
            // The next daemon has the terminal of the one before it, or it is
            // gone. Whether to start another is not for this view to decide.
            ConnectionIntent::Spawn(_) | ConnectionIntent::AuthorizedSpawn { .. }
                if authorized_existing || published.worker_unsaid.load(Ordering::Acquire) =>
            {
                (
                    PendingRequest::Attach,
                    ClientRequest::Attach {
                        terminal_id,
                        after_generation: published.snapshot_cursor(),
                        after_event_sequence: published.event_sequence.load(Ordering::Acquire),
                    },
                )
            }
            ConnectionIntent::Attach | ConnectionIntent::Observe => (
                PendingRequest::Attach,
                ClientRequest::Attach {
                    terminal_id,
                    after_generation: published.snapshot_cursor(),
                    after_event_sequence: published.event_sequence.load(Ordering::Acquire),
                },
            ),
            ConnectionIntent::AttachRecovered { .. } => {
                unreachable!("checked attachment already completed")
            }
            ConnectionIntent::Spawn(_) if defer_resume => {
                awaiting_spawn_probe = true;
                (
                    PendingRequest::AttachOrSpawn,
                    ClientRequest::Attach {
                        terminal_id,
                        after_generation: published.snapshot_cursor(),
                        after_event_sequence: published.event_sequence.load(Ordering::Acquire),
                    },
                )
            }
            ConnectionIntent::Spawn(spawn) | ConnectionIntent::AuthorizedSpawn { spawn, .. } => {
                (PendingRequest::Spawn, spawn.request(published.is_visible()))
            }
        };
        connection.send(&proof, &mut next_request_id, pending, kind, request);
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
    // Whoever paused as asked while the connection was down typed anew, and
    // hears only now that it was held back too.
    let mut held_untold = typing_held.is_some();
    let mut in_sight = false;
    let mut carriage = Carriage::Unknown;
    let mut provisional_frames = VecDeque::new();
    let mut provisional_bytes = 0_usize;
    loop {
        // Exact attachment or a deferred attach probe wakes its waiter, which
        // may immediately stop this handle. Do not restore presentation after
        // stop has been requested.
        if stop.is_requested() {
            published.clear_current_attachment();
            connection.close();
            return ConnectionEnd::Stop;
        }
        if presentation_restore_pending
            && !awaiting_spawn_probe
            && (!intent.requires_checked_attachment() || attached)
        {
            if outbox.keep_arrived() == Err(Stopped) {
                published.clear_current_attachment();
                connection.close();
                return ConnectionEnd::Stop;
            }
            // Before the reveal, whose first frame and whose program then
            // find the view as it was.
            for command in outbox.view(&published.frame()) {
                connection.send(
                    &proof,
                    &mut next_request_id,
                    pending,
                    PendingRequest::View(command.operation()),
                    command.into_request(terminal_id),
                );
            }
            connection.send(
                &proof,
                &mut next_request_id,
                pending,
                PendingRequest::View("restore hosted terminal visibility"),
                ClientRequest::SetVisibility {
                    terminal_id,
                    visibility: published.desired_visibility(),
                },
            );
            if let Some(request) = restored_output_observation(published, terminal_id) {
                connection.send(
                    &proof,
                    &mut next_request_id,
                    pending,
                    PendingRequest::View("restore terminal output observation"),
                    request,
                );
            }

            presentation_restore_pending = false;
        }
        published.expire_retained(Instant::now());
        if stop.is_requested() {
            published.clear_current_attachment();
            connection.close();
            return ConnectionEnd::Stop;
        }
        if attached && !in_sight {
            in_sight = true;
            if let Some(last) = typing_held {
                // What waits in the queue was typed without sight of the
                // terminal, however long connecting took.
                *last = Instant::now();
            }
            if negotiated.contains(Typing::CAPABILITY) {
                connection.send_typing(
                    &proof,
                    &mut next_request_id,
                    pending,
                    PendingRequest::Meet,
                    typist.meeting(terminal_id),
                );
            } else {
                carriage = Carriage::Plain;
                let account = typist.unrecorded();
                if account.close(published, outbox, typing_held) == Err(Stopped) {
                    return ConnectionEnd::Stop;
                }
            }
        }
        // Nothing goes out before the daemon has attached the terminal: it may
        // refuse to for the moment, and what was typed then stays for the next
        // attempt. Nor before a daemon that took over has said, right after,
        // what runs there: what was typed is for that program and no other.
        while carriage != Carriage::Unknown
            && !published.worker_unsaid.load(Ordering::Acquire)
            && connection.finishing.is_none()
            && pending.len() < MAX_IN_FLIGHT_REQUESTS
            && provisional_frames.is_empty()
        {
            if stop.is_requested() {
                published.clear_current_attachment();
                connection.close();
                return ConnectionEnd::Stop;
            }
            if let Some((number, typing)) = typist.send(terminal_id) {
                connection.send_typing(
                    &proof,
                    &mut next_request_id,
                    pending,
                    PendingRequest::Typed(number),
                    typing,
                );
                continue;
            }
            let Some(command) = outbox.next() else {
                break;
            };
            if matches!(command, ClientCommand::Stop) {
                published.clear_current_attachment();
                connection.close();
                return ConnectionEnd::Stop;
            }
            if !command.belongs_to_connection(connected_at) {
                continue;
            }
            if command.is_typed()
                && let Some(last) = typing_held
            {
                if last.elapsed() < TYPING_PAUSE {
                    *last = Instant::now();
                    published.typing_settled(1);
                    if matches!(command, ClientCommand::Paste(..)) {
                        published.hold_paste();
                    } else if std::mem::take(&mut held_untold) {
                        published.lose_typing();
                    }
                    continue;
                }
                *typing_held = None;
            }
            if carriage == Carriage::Numbered && Typist::takes(&command) {
                typist.keep(command);
                continue;
            }
            if let ClientCommand::CopySelection { request, .. } = &command {
                published
                    .copies_unanswered
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .push(*request);
            }
            let request = command.clone().into_request(terminal_id);
            connection.send(
                &proof,
                &mut next_request_id,
                pending,
                PendingRequest::Command(command),
                request,
            );
        }

        if attached && pending.len() < MAX_IN_FLIGHT_REQUESTS {
            let acknowledged = published.acknowledged_generation.load(Ordering::Acquire);
            if acknowledged > last_acknowledgement {
                connection.send(
                    &proof,
                    &mut next_request_id,
                    pending,
                    PendingRequest::Acknowledge,
                    ClientRequest::AcknowledgeRedraw {
                        terminal_id,
                        generation: acknowledged,
                    },
                );
                last_acknowledgement = acknowledged;
            }
        }

        let work = if attached && !provisional_frames.is_empty() {
            ClientWork::Server(provisional_frames.pop_front().unwrap())
        } else if let Some(until) = connection.finishing {
            if !pending.values().any(PendingRequest::is_open) {
                // Its last word could change nothing.
                return ConnectionEnd::Retry;
            }
            wait_for_last_words(stop, connection.incoming(), until)
        } else if (!attached || pending.len() < MAX_IN_FLIGHT_REQUESTS) && outbox.has_room() {
            wait_for_client_work(stop, outbox.arriving(), connection.incoming(), published)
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
                if presentation_restore_pending {
                    if outbox.keep(command) == Err(Stopped) {
                        published.clear_current_attachment();
                        connection.close();
                        return ConnectionEnd::Stop;
                    }
                } else {
                    outbox.queue(command);
                }
                continue;
            }
            ClientWork::Server(envelope) => envelope,
            ClientWork::Named(frame) => {
                if frame.version != connection.codec.protocol() || frame.proof != proof {
                    return ConnectionEnd::Retry;
                }
                let Ok(reply) = frame.decode_payload::<TypingReply>() else {
                    return ConnectionEnd::Retry;
                };
                let account = match pending.remove(&frame.request_id) {
                    Some(PendingRequest::Meet) => {
                        carriage = Carriage::Numbered;
                        typist.met(reply)
                    }
                    Some(PendingRequest::Typed(number)) if reply.taken => {
                        published.accept_input();
                        typist.answered(number, reply.known)
                    }
                    Some(PendingRequest::Typed(number)) => {
                        if let Some(command) = typist.missing(number) {
                            published.typing_settled(usize::from(command.is_typed()));
                            published.reject_input(
                                events,
                                command.operation(),
                                InputRejectionReason::Refused(TerminalCommandRefusal::Busy),
                            );
                        } else if connection.finishing.is_some() {
                            // The one before was turned away too, and this
                            // one waits with it for the next daemon.
                            pending.insert(frame.request_id, PendingRequest::TypedAway);
                        } else if carriage == Carriage::Numbered {
                            // The daemon made room for others and has to be
                            // met again, once for all that is on its way.
                            in_sight = false;
                            carriage = Carriage::Unknown;
                        }
                        continue;
                    }
                    _ => return ConnectionEnd::Retry,
                };
                if connection.finishing.is_none() {
                    reconnect.served();
                }
                if account.close(published, outbox, typing_held) == Err(Stopped) {
                    return ConnectionEnd::Stop;
                }
                continue;
            }
            ClientWork::CommandsClosed => {
                published.clear_current_attachment();
                connection.close();
                return ConnectionEnd::Stop;
            }
            ClientWork::ServerLeaving => return ConnectionEnd::Left,
            ClientWork::ServerClosed => return ConnectionEnd::Retry,
        };
        if envelope.version != connection.codec.protocol() {
            #[cfg(feature = "ui")]
            cagents::daemon_health::incompatible(
                socket,
                envelope.version,
                cagents::daemon_health::begin(),
            );
            return ConnectionEnd::Retry;
        }
        if envelope.proof != proof {
            return ConnectionEnd::Retry;
        }
        if (intent.requires_checked_attachment()
            || awaiting_spawn_probe
            || matches!(intent, ConnectionIntent::Observe))
            && !attached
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
                match published.observe_worker(instance) {
                    SeenWorker::Same => {}
                    SeenWorker::Replaced => {
                        let account = typist.replaced();
                        if account.close(published, outbox, typing_held) == Err(Stopped) {
                            return ConnectionEnd::Stop;
                        }
                    }
                    SeenWorker::Invalid => {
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
            }
            ServerMessage::Response { response } => {
                let Some(request_id) = envelope.request_id else {
                    return ConnectionEnd::Retry;
                };
                let Some(kind) = pending.remove(&request_id) else {
                    return ConnectionEnd::Retry;
                };
                published.typing_settled(usize::from(kind.is_typed()));
                if connection.finishing.is_none()
                    && !matches!(kind, PendingRequest::Attach | PendingRequest::AttachOrSpawn)
                {
                    reconnect.served();
                }
                // Diagnostic correlation only; IDs are scoped to this connection.
                if matches!(&kind, PendingRequest::Command(ClientCommand::Paste(..))) {
                    tracing::debug!(target: "cagents::terminal_input", %terminal_id, request_id,
                    stage = "rpc_result", outcome = if matches!(&response, ServerResponse::Accepted) {
                        "accepted"
                    } else {
                        "unexpected_response"
                    });
                }
                match (kind, response) {
                    (
                        PendingRequest::Attach | PendingRequest::AttachOrSpawn,
                        ServerResponse::Attached { terminal },
                    ) if terminal.session.id == terminal_id => {
                        awaiting_spawn_probe = false;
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
                        if !publish_attached_terminal(
                            published,
                            events,
                            &proof,
                            terminal,
                            matches!(intent, ConnectionIntent::Observe),
                        ) {
                            return ConnectionEnd::Retry;
                        }
                        attached = true;
                        reconnect.attached();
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
                        reconnect.attached();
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
                            connection.send(
                                &proof,
                                &mut next_request_id,
                                pending,
                                PendingRequest::Snapshot,
                                ClientRequest::Snapshot {
                                    terminal_id,
                                    after_generation: 0,
                                },
                            );
                            snapshot_pending = true;
                        }
                    }
                    (
                        PendingRequest::Acknowledge | PendingRequest::View(_),
                        ServerResponse::Accepted,
                    ) => {}
                    (PendingRequest::Command(command), ServerResponse::Accepted) => match command {
                        ClientCommand::ClearScrollback => {
                            published.publish_scrollback_clear(Ok(()));
                        }
                        ClientCommand::ShutdownTerminal(completed) => {
                            let _ = completed.try_send(());
                        }
                        command if command.is_input() => {
                            overtake(pending, request_id);
                            published.accept_input();
                        }
                        _ => {}
                    },
                    (
                        PendingRequest::Command(ClientCommand::CopySelection { request, .. }),
                        unexpected,
                    ) => {
                        published.copy_answered(request);
                        publish_event(
                            events,
                            published,
                            TerminalEvent::ClipboardText {
                                request,
                                result: Err(format!(
                                    "unexpected cagents daemon response: {unexpected:?}"
                                )),
                            },
                        );
                    }
                    (
                        PendingRequest::Command(
                            ClientCommand::AcknowledgeConversation(_)
                            | ClientCommand::Hibernate
                            | ClientCommand::ShutdownTerminal(_),
                        ),
                        _,
                    ) => return ConnectionEnd::Retry,
                    (PendingRequest::Command(command), unexpected) => {
                        publish_unexpected(events, published, command.operation(), &unexpected);
                    }
                    (PendingRequest::View(operation), unexpected) => {
                        publish_unexpected(events, published, operation, &unexpected);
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
                        Some(PendingRequest::Command(ClientCommand::Paste(..)))
                    )
                {
                    tracing::debug!(target: "cagents::terminal_input", %terminal_id, request_id,
                    stage = "rpc_result", outcome = if error.code == ProtocolErrorCode::QueueFull {
                        "queue_full"
                    } else {
                        "refused"
                    });
                }
                if is_turned_away(&error) {
                    // It takes nothing more of what is in flight either, and
                    // may say so with its last word. The runtime stays, and
                    // nobody hears of this: the next daemon either has the
                    // terminal or names a proof of its own, which hands off to
                    // the UI's ownership-checked recovery.
                    published.refused(&error.message);
                    connection.finish();
                    if let Some(id) = envelope.request_id {
                        match pending.remove(&id) {
                            Some(PendingRequest::Command(command)) => {
                                pending.insert(id, PendingRequest::TurnedAway(command));
                            }
                            Some(PendingRequest::Typed(number)) => {
                                typist.turned_away(number);
                                pending.insert(id, PendingRequest::TypedAway);
                            }
                            _ => {}
                        }
                    }
                    continue;
                }
                let Some(request_id) = envelope.request_id else {
                    // The daemon severed this connection on its own — it fell
                    // behind its delivery queue, or the daemon is at capacity.
                    // The frame carries the only accurate reason the UI can
                    // report once trying again ends; without it a drop looks
                    // like a dead daemon.
                    if error.retryable {
                        published.refused(&error.message);
                        return ConnectionEnd::Retry;
                    }
                    published.give_up(error.message.clone());
                    publish_protocol_error(events, published, "cagents daemon connection", error);
                    return ConnectionEnd::Stop;
                };
                let request = match pending.remove(&request_id) {
                    Some(PendingRequest::Meet) => {
                        // It keeps no record of this terminal.
                        tracing::debug!(target: "cagents::terminal::hosted", %terminal_id, message = %error.message, "what is typed is not numbered");
                        carriage = Carriage::Plain;
                        let account = typist.unrecorded();
                        if account.close(published, outbox, typing_held) == Err(Stopped) {
                            return ConnectionEnd::Stop;
                        }
                        reconnect.served();
                        continue;
                    }
                    Some(PendingRequest::Typed(number)) => match typist.refused(number) {
                        Some(command) => Some(PendingRequest::Command(command)),
                        None => continue,
                    },
                    request => request,
                };
                let typed = request.as_ref().is_some_and(PendingRequest::is_typed);
                published.typing_settled(usize::from(typed));
                if matches!(request, Some(PendingRequest::AttachOrSpawn))
                    && error.code == ProtocolErrorCode::TerminalNotFound
                {
                    awaiting_spawn_probe = false;
                    provisional_frames.clear();
                    provisional_bytes = 0;
                    if stop.is_requested() {
                        published.clear_current_attachment();
                        connection.close();
                        return ConnectionEnd::Stop;
                    }
                    let ConnectionIntent::Spawn(spawn) = intent else {
                        unreachable!("only Spawn intents probe attachment before spawning");
                    };
                    connection.send(
                        &proof,
                        &mut next_request_id,
                        pending,
                        PendingRequest::Spawn,
                        spawn.request(published.is_visible()),
                    );
                    continue;
                }
                // An older compatible daemon only recognizes this request on
                // native chat. Refusal of the optional attention operation
                // does not indicate a broken PTY attachment.
                if matches!(
                    request,
                    Some(PendingRequest::Command(
                        ClientCommand::AcknowledgeConversation(_)
                    ))
                ) && error.code != ProtocolErrorCode::ProofMismatch
                {
                    tracing::debug!(target: "cagents::terminal::hosted",%terminal_id, message = %error.message, "terminal conversation read was refused");
                    continue;
                }
                // Version, proof and request correlation establish that
                // these individual refusals leave the attachment intact.
                match (
                    &request,
                    TerminalCommandRefusal::from_protocol_error(&error),
                ) {
                    (Some(PendingRequest::Command(command)), Some(refusal))
                        if command.is_input() =>
                    {
                        published.reject_input(
                            events,
                            command.operation(),
                            InputRejectionReason::Refused(refusal),
                        );
                        continue;
                    }
                    (
                        Some(PendingRequest::Command(ClientCommand::ClearScrollback)),
                        Some(refusal),
                    ) => {
                        published.publish_scrollback_clear(Err(refusal));
                        continue;
                    }
                    _ => {}
                }
                let copy_request = match &request {
                    Some(PendingRequest::Command(ClientCommand::CopySelection {
                        request, ..
                    })) => Some(*request),
                    _ => None,
                };
                let retry = error.retryable && error.code != ProtocolErrorCode::ProofMismatch;
                if retry
                    && matches!(
                        request,
                        Some(
                            PendingRequest::Attach
                                | PendingRequest::AttachOrSpawn
                                | PendingRequest::Spawn
                        )
                    )
                {
                    // The terminal is still to be attached, as by a daemon that
                    // is taking it over. Until trying ends, its pane keeps what
                    // it shows and nobody hears of this.
                    published.refused(&error.message);
                    return ConnectionEnd::Retry;
                }
                if matches!(request, Some(PendingRequest::Attach))
                    && published.worker_unsaid.load(Ordering::Acquire)
                {
                    // Another daemon answers, and it hasn't got the terminal:
                    // the one this view was with is gone, and not just a view.
                    return reject_handshake(events, published, stop, error);
                }
                let mut attachment_failed = false;
                let operation = match request {
                    Some(PendingRequest::Attach | PendingRequest::AttachOrSpawn) => {
                        awaiting_spawn_probe = false;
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
                    Some(PendingRequest::View(operation)) => operation,
                    Some(
                        PendingRequest::Command(command)
                        | PendingRequest::TurnedAway(command)
                        | PendingRequest::Overtaken(command),
                    ) => command.operation(),
                    Some(
                        PendingRequest::Meet | PendingRequest::Typed(_) | PendingRequest::TypedAway,
                    )
                    | None => {
                        return ConnectionEnd::Retry;
                    }
                };
                let fatal =
                    !retry && (attachment_failed || error.code == ProtocolErrorCode::ProofMismatch);
                if typed && (fatal || retry) {
                    // The connection ends on it, and so may what followed it.
                    published.lose_typing();
                    *typing_held = Some(Instant::now());
                }
                if fatal {
                    published.give_up(format!("{operation}: {}", error.message));
                }
                if let Some(request) = copy_request {
                    published.copy_answered(request);
                    publish_event(
                        events,
                        published,
                        TerminalEvent::ClipboardText {
                            request,
                            result: Err(error.message),
                        },
                    );
                } else {
                    publish_protocol_error(events, published, operation, error);
                }
                if fatal {
                    return ConnectionEnd::Stop;
                }
                if retry {
                    return ConnectionEnd::Retry;
                }
                reconnect.served();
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
                    connection.send(
                        &proof,
                        &mut next_request_id,
                        pending,
                        PendingRequest::Snapshot,
                        ClientRequest::Snapshot {
                            terminal_id,
                            after_generation: published.snapshot_cursor(),
                        },
                    );
                    snapshot_pending = true;
                }
            }
            ServerMessage::Snapshot {
                terminal_id: snapshot_id,
                snapshot,
            } if envelope.request_id.is_none() && snapshot_id == terminal_id => {
                if !published.apply(snapshot) && !snapshot_pending {
                    connection.send(
                        &proof,
                        &mut next_request_id,
                        pending,
                        PendingRequest::Snapshot,
                        ClientRequest::Snapshot {
                            terminal_id,
                            after_generation: 0,
                        },
                    );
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
                    connection.send(
                        &proof,
                        &mut next_request_id,
                        pending,
                        PendingRequest::Snapshot,
                        ClientRequest::Snapshot {
                            terminal_id,
                            after_generation: published.snapshot_cursor(),
                        },
                    );
                    snapshot_pending = true;
                }
            }
            ServerMessage::HostShuttingDown if envelope.request_id.is_none() => {
                connection.finish();
            }
            _ => return ConnectionEnd::Retry,
        }
    }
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
                    | TerminalEvent::ClipboardText { result: Err(_), .. }
            ) {
                published.observe_agent_activity(events, None)?;
            }
            let copied = match &event {
                TerminalEvent::ClipboardText { request, .. } => Some(*request),
                _ => None,
            };
            events.try_send(event)?;
            if let Some(request) = copied {
                published.copy_answered(request);
            }
        }
    }
    published.event_sequence.store(sequence, Ordering::Release);
    published.request_semantic_wake();
    Ok(())
}

fn reject_handshake(
    events: &Sender<TerminalEvent>,
    published: &HostedPublishedState,
    stop: &WorkerStop,
    error: ProtocolError,
) -> ConnectionEnd {
    if error.failure_class().reason == ProtocolErrorCode::DaemonShutdownCommitted {
        return ConnectionEnd::Retry;
    }
    // A reconnect can recover transport failures, but this handle may never
    // target another incarnation, even when the protocol marks it retryable.
    let retry = error.retryable && error.code != ProtocolErrorCode::ProofMismatch;
    if retry {
        published.refused(&error.message);
        return ConnectionEnd::Retry;
    }

    published.give_up(error.message.clone());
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

fn publish_unexpected(
    events: &Sender<TerminalEvent>,
    published: &HostedPublishedState,
    operation: &'static str,
    response: &ServerResponse,
) {
    publish_event(
        events,
        published,
        TerminalEvent::Error {
            operation,
            message: format!("unexpected cagents daemon response: {response:?}"),
        },
    );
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
mod tests;
