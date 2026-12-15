//! Native chat connection to the same authenticated daemon as hosted terminals.
use super::{Command, Intent, Session, Snapshot, StartFailure};
use crate::{
    account::LiveReport,
    agent::ActivityState,
    device::DeviceEndpoint,
    model::{HostSessionProof, TerminalId},
    terminal_ipc::{
        self as ipc, ClientEnvelope, ClientRequest, FrameCodec, PROTOCOL_VERSION, ServerEnvelope,
        ServerMessage, ServerResponse,
        client_session::{
            DeadlineReader, DeadlineWriter, ReplyError, connect_until, validate_reply,
        },
        named::Operation as _,
    },
};
use arc_swap::ArcSwap;
use std::{
    collections::{BTreeMap, VecDeque},
    io,
    net::Shutdown,
    os::unix::net::UnixStream,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

// Native holder startup can spend 30 seconds sending its control request and
// another 30 seconds receiving the reply. Leave room for the daemon response
// and a busy desktop scheduler.
mod append;

/// How long the agent's process may miss transcript reads before the reader
/// shows that it is not responding.
const UNANSWERED_GRACE: Duration = Duration::from_secs(15);
const CHAT_ATTACH_TIMEOUT: Duration = Duration::from_secs(70);
const CHAT_IO_TIMEOUT: Duration = Duration::from_secs(5);
const CHAT_LOOKUP_TIMEOUT: Duration = Duration::from_secs(20);

pub fn restore_intent(intent: Intent, policy: crate::instance::WindowRestorePolicy) -> Intent {
    if intent == Intent::Restore && policy == crate::instance::WindowRestorePolicy::ExistingOnly {
        Intent::RestoreExisting
    } else {
        intent
    }
}

/// The connection a conversation opened with `intent` goes on over, to the
/// daemon at `endpoint`. A recovery attachment reaches only a daemon that
/// already runs, over a bare connection; anything else proves the daemon
/// ready, starting it where none runs, and goes on over the connection that
/// proved it.
fn chat_stream(endpoint: DeviceEndpoint, intent: Intent) -> Result<ChatStream, StartFailure> {
    if intent == Intent::RestoreExisting {
        let socket = endpoint
            .existing_socket_path()
            .map_err(|error| StartFailure::from(error.to_string()))?;
        // Nothing answered: whatever the conversation's state, the daemon
        // or the device that hosts it is out of reach.
        connect_daemon(&socket).map(ChatStream::from).map_err(|e| {
            unreached(
                endpoint,
                format!("Cannot connect to the proven chat daemon: {e}"),
            )
        })
    } else {
        crate::terminal::connect_ready_daemon_for_explicit_action_at(endpoint)
            .map(ChatStream::from)
            .map_err(|error| error.to_string().into())
    }
}

/// A connection a native chat goes on over: either one whose control
/// handshake already proved the daemon, which the chat continues on instead
/// of connecting and handshaking again, or a bare one it handshakes itself.
/// The daemon treats a connection after its `Connect` alike whoever sent it.
/// Only the chat's own `Connect` can name the daemon it must reach, so a
/// proven connection checks that proof as the daemon would.
enum ChatStream {
    Proven {
        stream: UnixStream,
        proof: HostSessionProof,
        can_open_history: bool,
        can_resolve_existing: bool,
    },
    Bare(UnixStream),
}

impl From<UnixStream> for ChatStream {
    fn from(stream: UnixStream) -> Self {
        Self::Bare(stream)
    }
}

impl From<crate::control::ControlClient> for ChatStream {
    fn from(client: crate::control::ControlClient) -> Self {
        let can_open_history = client.supports(ipc::named::ChatOpenHistory::CAPABILITY);
        let can_resolve_existing = client.supports(ipc::named::ResolveExistingChat::CAPABILITY);
        let (stream, proof) = client.into_handshaken_stream();
        Self::Proven {
            stream,
            proof,
            can_open_history,
            can_resolve_existing,
        }
    }
}

impl From<crate::terminal::ReadyDaemon> for ChatStream {
    fn from(ready: crate::terminal::ReadyDaemon) -> Self {
        ready.client.into()
    }
}

/// An account switch that failed before asking the daemon for anything, so
/// the original conversation is untouched whatever the cause. An update in
/// progress is the daemon busy with another operation. A daemon that took
/// the connection but did not finish the handshake in time may be held by a
/// long operation or hung, which the client cannot tell apart.
fn switch_unadmitted(error: crate::terminal::HostedTerminalStartError) -> StartFailure {
    use crate::{control::ControlError, terminal::HostedTerminalStartError};
    let recovery = match &error {
        HostedTerminalStartError::UpdateInProgress(_) => super::Recovery::Busy,
        HostedTerminalStartError::HostProtocol(ControlError::ReplyTimeout { .. }) => {
            super::Recovery::Unresponsive
        }
        // Nothing proves a selected device's daemon ready, so the connection
        // handed to the switch is its first, and its handshake fails as the
        // switch's own did: as `switch_unasked` tells its causes apart.
        HostedTerminalStartError::Connect(ControlError::ReplyTimeout { .. }) => {
            return switch_unasked(HandshakeError::Unanswered(error.to_string()));
        }
        HostedTerminalStartError::Connect(ControlError::Remote {
            code,
            message,
            retryable,
        }) => {
            return switch_unasked(HandshakeError::Protocol(ipc::ProtocolError::new(
                *code,
                message.clone(),
                *retryable,
            )));
        }
        _ => super::Recovery::Unreached,
    };
    StartFailure {
        message: error.to_string(),
        recovery,
    }
}

fn start_failure(error: ipc::ProtocolError) -> StartFailure {
    use super::Recovery;
    use ipc::{ProtocolErrorCode, RetryAdvice};

    let class = error.failure_class();
    let recovery = match class.reason {
        ProtocolErrorCode::AccountRemoved => Recovery::Account(None),
        ProtocolErrorCode::ManagedAccountRemoved(removed) => Recovery::Account(Some(removed)),
        ProtocolErrorCode::ChatCapacity => Recovery::Capacity,
        ProtocolErrorCode::DaemonBusy if class.is_daemon_busy() => Recovery::Busy,
        ProtocolErrorCode::NotAdmitted => Recovery::NotAdmitted,
        ProtocolErrorCode::AccountSwitchSourceClosed => Recovery::AccountSwitchSourceClosed,
        ProtocolErrorCode::TerminalHandoffSourceClosed => Recovery::TerminalHandoffSourceClosed,
        _ => match class.retry_advice() {
            RetryAdvice::Retry => Recovery::Retry,
            RetryAdvice::AfterStartupRecovery => Recovery::UpdateRecovery,
            RetryAdvice::Reopen => Recovery::UpdateStopped,
            RetryAdvice::AfterRestart => Recovery::AfterRestart,
            RetryAdvice::None => Recovery::Blocked,
        },
    };
    StartFailure {
        message: error.message,
        recovery,
    }
}

/// Stack ranges are virtual reservations, not committed memory. A profiler
/// can intersect these ranges with smaps RSS/PSS rather than multiplying an
/// assumed stack size by the number of chat workers.
fn trace_worker_stack(role: &'static str) {
    #[cfg(target_os = "linux")]
    if tracing::enabled!(target: "cagents::memory", tracing::Level::TRACE) {
        // SAFETY: pthread initializes attr on success; all output pointers are
        // live local storage and the initialized attribute is destroyed once.
        unsafe {
            let mut attr = std::mem::MaybeUninit::<libc::pthread_attr_t>::uninit();
            if libc::pthread_getattr_np(libc::pthread_self(), attr.as_mut_ptr()) != 0 {
                return;
            }
            let mut attr = attr.assume_init();
            let mut base = std::ptr::null_mut();
            let mut bytes = 0;
            let mut guard_bytes = 0;
            let valid = libc::pthread_attr_getstack(&attr, &mut base, &mut bytes) == 0;
            let _ = libc::pthread_attr_getguardsize(&attr, &mut guard_bytes);
            let _ = libc::pthread_attr_destroy(&mut attr);
            if valid {
                tracing::trace!(target: "cagents::memory", process_id = std::process::id(), owner = "thread_stack", role,
                    thread_id = libc::syscall(libc::SYS_gettid) as u64,
                    stack_base = base as usize, reserved_stack_bytes = bytes, guard_bytes);
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = role;
}

fn connect_daemon(path: &std::path::Path) -> io::Result<UnixStream> {
    #[cfg(feature = "ui")]
    let health_request = crate::daemon_health::begin();
    let result = connect_until(path, Instant::now() + CHAT_IO_TIMEOUT, || false);
    #[cfg(feature = "ui")]
    crate::daemon_health::connection_io(path, &result, health_request);
    result
}

/// Whether a read failed because its timeout passed with no answer.
fn frame_timed_out(error: &ipc::FrameError) -> bool {
    matches!(
        error,
        ipc::FrameError::Io(io_error)
            if matches!(
                io_error.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
            )
    )
}

fn frame_read_error(error: ipc::FrameError, timeout: Duration) -> String {
    if !frame_timed_out(&error) {
        return format!("Cannot decode matched daemon protocol: {error}");
    }
    format!(
        "the daemon did not answer within {}",
        crate::control::reply_budget(timeout)
    )
}

/// A conversation's subagents by the address their provider gives them, each
/// with the ID the snapshot lists it under. Shared, so a surface can keep a
/// copy for every frame without copying the addresses.
pub type AgentAddresses = Arc<BTreeMap<String, String>>;

/// Adds the addresses not yet known, which keep the agent they first named,
/// and says whether any was.
fn learn_addresses(known: &mut AgentAddresses, addresses: Vec<super::AgentAddress>) -> bool {
    let new = addresses
        .into_iter()
        .filter(|address| !known.contains_key(&address.address))
        .collect::<Vec<_>>();
    if new.is_empty() {
        return false;
    }
    let known = Arc::make_mut(known);
    for address in new {
        known.entry(address.address).or_insert(address.subagent);
    }
    true
}

#[derive(Debug, Clone)]
pub enum Wake {
    Changed,
    Observed,
    /// Consume the newest state with `take_activity`; never fetches a transcript.
    Activity,
    /// Consume the reports with `take_account_usage`.
    AccountUsage,
    /// The daemon's judgement of the usage limit stopping the conversation
    /// changed; read it with `limit`.
    Limit,
    /// The daemon said how the provider addresses more of the conversation's
    /// subagents; read them with `agent_addresses`.
    AgentAddresses,
    /// What the provider will run by itself changed; read it with
    /// `schedule`. Hidden conversations are told too.
    Schedule,
    /// The answer to a side question. Only the surface that asked knows its
    /// identifier; any other leaves it alone.
    SideAnswer(super::SideAnswer),
    Disconnected(String),
    ExitedQueue(TerminalId, Vec<super::QueuedMessage>),
    /// The authenticated source and whole queue of an attached or archived
    /// ended provider, independent of the current presentation descriptor.
    CompletedQueue {
        source: Box<Session>,
        messages: Vec<super::QueuedMessage>,
        current: bool,
    },
}
#[derive(Clone)]
pub struct ClientHandle {
    inner: Arc<Inner>,
}
struct CompletedQueueNotice {
    source: Session,
    execution: Option<uuid::Uuid>,
    current: bool,
}

fn remember_queue_execution(
    seen: &mut [Option<uuid::Uuid>; 2],
    execution: uuid::Uuid,
) -> Result<bool, &'static str> {
    if seen.contains(&Some(execution)) {
        return Ok(false);
    }
    let slot = seen
        .iter_mut()
        .find(|entry| entry.is_none())
        .ok_or("Too many native queue receipts for one attachment")?;
    *slot = Some(execution);
    Ok(true)
}

struct CompletedQueueRead {
    notice: CompletedQueueNotice,
    request: u64,
    collector: Option<ipc::ExitedQueueCollector>,
}

impl CompletedQueueRead {
    fn begin(
        wire: &Mutex<Wire>,
        proof: &HostSessionProof,
        next: &AtomicU64,
        notice: CompletedQueueNotice,
    ) -> Result<Self, String> {
        if notice.source.proof.as_ref() != Some(proof) {
            return Err("Completed chat queue names a different daemon".into());
        }
        let request = next.fetch_add(1, Ordering::Relaxed);
        transmit(
            wire,
            proof,
            request,
            ClientRequest::ChatReadExitedQueue {
                source: notice.source.clone(),
                execution: notice.execution,
            },
        )?;
        Ok(Self {
            notice,
            request,
            collector: None,
        })
    }

    fn accept(
        mut self,
        wire: &Mutex<Wire>,
        proof: &HostSessionProof,
        next: &AtomicU64,
        message: ServerMessage,
        wake: &dyn Fn(Wake),
    ) -> Result<Option<Self>, String> {
        match message {
            ServerMessage::Response {
                response: ServerResponse::ChatExitedQueue { source, queued },
            } if self.collector.is_none() && source == self.notice.source.id => {
                let Some(first) = queued else {
                    return Ok(None);
                };
                self.collector = Some(
                    ipc::ExitedQueueCollector::start(source, first)
                        .map_err(|_| "Invalid first page of a completed chat queue")?,
                );
            }
            ServerMessage::Response {
                response: ServerResponse::ChatExitedQueuePage { source, page },
            } => {
                self.collector
                    .as_mut()
                    .ok_or("Unexpected continuation of a completed chat queue")?
                    .append(source, page)
                    .map_err(|_| "Invalid continuation of a completed chat queue")?;
            }
            ServerMessage::Error(error) => {
                return Err(format!(
                    "Could not recover held chat input ({}). Reconnect to retry.",
                    error.message
                ));
            }
            _ => return Err("Unexpected response to a completed chat queue read".into()),
        }
        let Some(collector) = self.collector.take() else {
            return Ok(None);
        };
        if let Some(page) = collector.next_request() {
            self.request = next.fetch_add(1, Ordering::Relaxed);
            transmit(wire, proof, self.request, page)?;
            self.collector = Some(collector);
            return Ok(Some(self));
        }
        let queue = collector
            .finish()
            .map_err(|_| "Invalid completed chat queue payload")?;
        wake(Wake::CompletedQueue {
            source: Box::new(self.notice.source),
            messages: queue.messages,
            current: self.notice.current,
        });
        Ok(None)
    }
}

struct Wire {
    stream: UnixStream,
    codec: FrameCodec,
    body_requested: Arc<AtomicBool>,
    /// Whether the last visibility this connection sent was visible. The
    /// daemon refuses reads from a hidden subscriber, and visibility is sent
    /// from its own worker, so a read goes out only behind a visible frame.
    announced: bool,
    /// How many hidden frames this connection has sent. A read refused
    /// because a hide overtook it on the daemon is told apart by this count
    /// having moved since the read was sent.
    hidings: u64,
}
struct PendingCommand {
    prompt: bool,
    awaits_prompt_receipt: bool,
    reply: crossbeam_channel::Sender<Result<Option<crate::model::TerminalSession>, StartFailure>>,
}
impl PendingCommand {
    fn disconnected(self, detail: &str) {
        let error = if self.awaits_prompt_receipt {
            super::failure::delivery::LOST_DELIVERY_OUTCOME
        } else {
            detail
        };
        let _ = self.reply.try_send(Err(error.into()));
    }
}
type Pending = Arc<Mutex<BTreeMap<u64, PendingCommand>>>;
type FilePending =
    Arc<Mutex<BTreeMap<u64, crossbeam_channel::Sender<Result<super::FileChangeReply, String>>>>>;
type TextCopyPending =
    Arc<Mutex<BTreeMap<u64, crossbeam_channel::Sender<Result<super::TextCopyPage, String>>>>>;
const TEXT_COPY_TIMEOUT: Duration = Duration::from_secs(40);

struct TextCopyReservation<'a>(&'a AtomicUsize);

impl Drop for TextCopyReservation<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// A daemon timestamp paired with local receipt time. It survives delayed UI
/// hydration and advances while the provider is quiet without relying on the
/// display machine's wall clock.
#[derive(Clone, Copy, Debug)]
pub struct SourceClock {
    sampled_at: u64,
    received_at: Instant,
}

impl SourceClock {
    fn from_sample(sampled_at: Option<u64>, received_at: Instant) -> Option<Self> {
        sampled_at.map(|sampled_at| Self {
            sampled_at,
            received_at,
        })
    }

    fn observe(clock: &mut Option<Self>, sampled_at: Option<u64>, received_at: Instant) {
        if let Some(mut next) = Self::from_sample(sampled_at, received_at) {
            // Network jitter and wall-clock adjustments must not make a live
            // duration count backwards on the next publication.
            if let Some(previous) = clock {
                next.sampled_at = next.sampled_at.max(previous.at(received_at));
            }
            *clock = Some(next);
        }
    }

    pub fn now(self) -> u64 {
        self.at(Instant::now())
    }

    pub fn at(self, now: Instant) -> u64 {
        self.sampled_at.saturating_add(
            u64::try_from(now.saturating_duration_since(self.received_at).as_millis())
                .unwrap_or(u64::MAX),
        )
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn for_test(sampled_at: u64, received_at: Instant) -> Self {
        Self {
            sampled_at,
            received_at,
        }
    }
}

/// An exact recovery authenticated on one daemon stream and confirmed by its
/// grant-bound attachment. This is deliberately neither serializable nor
/// constructible from descriptors outside the handshake.
#[derive(Clone, Debug)]
pub struct UpgradeRecovery {
    sessions: (Session, Session),
    kind: UpgradeRecoveryKind,
}

#[derive(Clone, Copy, Debug)]
enum UpgradeRecoveryKind {
    Exact,
    FirstIdentity,
    BoundRetainedReset,
    StoppedHistory,
}

impl UpgradeRecovery {
    /// Shape alone authorizes only an exact lineage query, never activation or
    /// persistence. Only the authenticated handshake can produce a witness.
    pub fn is_candidate(source: &Session, replacement: &Session) -> bool {
        Self::candidate(source, replacement).is_some()
    }

    fn candidate(source: &Session, replacement: &Session) -> Option<UpgradeRecoveryKind> {
        if super::is_upgrade_recovery(source, replacement) {
            return Some(UpgradeRecoveryKind::Exact);
        }
        if super::is_upgrade_identity_learning(source, replacement) {
            return Some(UpgradeRecoveryKind::FirstIdentity);
        }
        // A shared view can echo the live descriptor before the provider
        // names its conversation. A stopped history projection changes the
        // host proof or switches a retained session to reconnect-only.
        if (source.native_continuity.retains_provider() || source.launch.session_id.is_none())
            && (source.proof != replacement.proof
                || source.native_continuity != replacement.native_continuity)
            && source.has_valid_native_continuity()
            && replacement.is_saved_history_projection_of(source)
        {
            return Some(UpgradeRecoveryKind::StoppedHistory);
        }
        if !matches!(
            source.native_continuity,
            super::NativeContinuity::RetainedClaudeActor { protocol: 2 }
        ) || !source.has_valid_native_continuity()
            || source.launch.session_id.is_none()
            || replacement.launch.session_id.is_none()
            || source.launch.session_id == replacement.launch.session_id
        {
            return None;
        }
        // Shape validation alone grants no authority. The HOST must resolve
        // the exact issued alias and bind this stream's attachment to that
        // helper, including its actor identity and attachment epoch.
        let mut normalized = source.clone();
        normalized.launch.session_id = replacement.launch.session_id.clone();
        super::is_upgrade_recovery(&normalized, replacement)
            .then_some(UpgradeRecoveryKind::BoundRetainedReset)
    }

    fn confirmed(
        source: Session,
        replacement: Session,
        attached: &Session,
        snapshot: &Snapshot,
    ) -> Result<Self, StartFailure> {
        if attached != &replacement || snapshot.session_id != replacement.launch.session_id {
            return Err(
                "The attached conversation did not confirm the daemon's exact upgrade replacement"
                    .into(),
            );
        }
        let kind = Self::candidate(&source, &replacement)
            .ok_or("The authenticated upgrade changed the saved conversation configuration")?;
        if matches!(kind, UpgradeRecoveryKind::StoppedHistory)
            && (!snapshot.exited || snapshot.read_only_reason.is_none())
        {
            return Err("The daemon did not confirm a stopped, read-only conversation".into());
        }
        Ok(Self {
            sessions: (source, replacement),
            kind,
        })
    }

    pub fn source(&self) -> &Session {
        &self.sessions.0
    }
    pub fn replacement(&self) -> &Session {
        &self.sessions.1
    }

    pub fn validate(&self) -> bool {
        matches!(
            (
                self.kind,
                Self::candidate(self.source(), self.replacement())
            ),
            (UpgradeRecoveryKind::Exact, Some(UpgradeRecoveryKind::Exact))
                | (
                    UpgradeRecoveryKind::FirstIdentity,
                    Some(UpgradeRecoveryKind::FirstIdentity)
                )
                | (
                    UpgradeRecoveryKind::BoundRetainedReset,
                    Some(UpgradeRecoveryKind::BoundRetainedReset)
                )
                | (
                    UpgradeRecoveryKind::StoppedHistory,
                    Some(UpgradeRecoveryKind::StoppedHistory)
                )
        )
    }
}

/// One immutable, coherent presentation. Append evidence owns only bounded
/// Weak item edges; neither hidden state nor lineage keeps transcript bodies.
struct Publication {
    owned: Option<Box<RetiredPublication>>,
    retirement: Arc<ClientRetirement>,
    // One exact connection reader, registered inside its owned thread. This
    // preserves producer-side destruction backpressure without labeling callers
    // or trusting the thread which happened to construct the attach snapshot.
    source_thread: Arc<std::sync::OnceLock<std::thread::ThreadId>>,
}

struct PublicationPayload {
    snapshot: Arc<Snapshot>,
    clock: Option<SourceClock>,
    resident: bool,
    lineage: append::Lineage,
    // Ready before installation: hide performs no body/metadata derivation.
    // Metadata nodes have no pair and own no body or append authority.
    hidden: Option<Arc<Publication>>,
    #[cfg(any(test, feature = "test-support"))]
    retirement_complete: Mutex<Option<std::sync::mpsc::Sender<std::thread::ThreadId>>>,
}

impl std::ops::Deref for Publication {
    type Target = PublicationPayload;

    fn deref(&self) -> &Self::Target {
        &self
            .owned
            .as_ref()
            .expect("held until Publication::drop")
            .payload
    }
}

impl Drop for Publication {
    fn drop(&mut self) {
        if let Some(retired) = self.owned.take() {
            // ArcSwap guards can become last owners on a presentation reader.
            // Retire on EVERY final Publication path, not only hide/swap paths.
            if self
                .source_thread
                .get()
                .is_some_and(|id| *id == thread::current().id())
            {
                // Ordinary producer swaps keep their existing disposal cost;
                // only a different final owner hands this work to the reaper.
                retired.finish();
            } else {
                self.retirement.enqueue(RetirementJob::Publication(retired));
            }
        }
    }
}

struct RetiredPublication {
    payload: PublicationPayload,
    next: Option<RetirementJob>,
}

impl RetiredPublication {
    fn finish(self: Box<Self>) {
        debug_assert!(self.next.is_none());
        #[cfg(any(test, feature = "test-support"))]
        let complete = self
            .payload
            .retirement_complete
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take();
        // Snapshot/control vectors, weak lineage and ready metadata ownership
        // all belong to this same node, regardless of the last Arc's thread.
        drop(self);
        #[cfg(any(test, feature = "test-support"))]
        if let Some(complete) = complete {
            let _ = complete.send(thread::current().id());
        }
    }
}

impl Publication {
    fn owned(
        snapshot: Snapshot,
        clock: Option<SourceClock>,
        resident: bool,
        lineage: append::Lineage,
        hidden: Option<Arc<Publication>>,
        source_thread: Arc<std::sync::OnceLock<std::thread::ThreadId>>,
    ) -> Arc<Self> {
        // The connection starts this owner before any handshake/body admission.
        // Direct test constructors use the same fallible process initialization.
        let retirement = ClientRetirement::shared()
            .expect("client retirement must prestart before body admission");
        Arc::new(Self {
            owned: Some(Box::new(RetiredPublication {
                payload: PublicationPayload {
                    snapshot: Arc::new(snapshot),
                    clock,
                    resident,
                    lineage,
                    hidden,
                    #[cfg(any(test, feature = "test-support"))]
                    retirement_complete: Mutex::new(None),
                },
                next: None,
            })),
            retirement,
            source_thread,
        })
    }

    fn initial(snapshot: Snapshot) -> Arc<Self> {
        let clock = SourceClock::from_sample(snapshot.sampled_at, Instant::now());
        Self::resident(
            snapshot,
            clock,
            append::Lineage::default(),
            Arc::new(std::sync::OnceLock::new()),
        )
    }

    fn resident(
        snapshot: Snapshot,
        clock: Option<SourceClock>,
        lineage: append::Lineage,
        source_thread: Arc<std::sync::OnceLock<std::thread::ThreadId>>,
    ) -> Arc<Self> {
        let mut metadata = snapshot.clone();
        metadata.evict_transcript();
        let hidden = Self::owned(
            metadata,
            clock,
            false,
            append::Lineage::default(),
            None,
            source_thread.clone(),
        );
        Self::owned(snapshot, clock, true, lineage, Some(hidden), source_thread)
    }

    fn next(
        base: &Self,
        mut snapshot: Snapshot,
        resident: bool,
        lineage: append::Lineage,
    ) -> Arc<Self> {
        snapshot.active_model = base.snapshot.active_model.clone();
        snapshot.active_model_revision = base.snapshot.active_model_revision;
        let mut clock = base.clock;
        SourceClock::observe(&mut clock, snapshot.sampled_at, Instant::now());
        if resident {
            Self::resident(snapshot, clock, lineage, base.source_thread.clone())
        } else {
            Self::owned(
                snapshot,
                clock,
                false,
                append::Lineage::default(),
                None,
                base.source_thread.clone(),
            )
        }
    }
}

// Local readability ownership, independent of daemon/provider ownership and
// ordinary offscreen interest. A frozen UI projection replaces the client's
// final-body fallback only for this exact connection.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum BodyOwner {
    #[default]
    Client,
    FrozenProjection,
}

#[derive(Default)]
struct PublicationPolicy {
    revision: u64,
    body_owner: BodyOwner,
}

struct Publications {
    current: ArcSwap<Publication>,
    // Only writers use this gate. All body derivation and destruction happens
    // outside it; UI presentation readers never acquire a producer lock.
    commit: Mutex<PublicationPolicy>,
}

impl Publications {
    fn new(snapshot: Snapshot) -> Self {
        Self {
            current: ArcSwap::from(Publication::initial(snapshot)),
            commit: Mutex::new(PublicationPolicy::default()),
        }
    }

    fn bind_source_thread(&self) {
        self.current
            .load()
            .source_thread
            .set(thread::current().id())
            .expect("one owned reader per publication lineage");
    }

    /// Pair the installed identity with body-policy revision before deriving
    /// any proposal. Metadata can be the base of a full response, so identity
    /// alone cannot fence a hide/show cycle while that response is built.
    fn capture(&self) -> (Arc<Publication>, u64) {
        let revision = self.commit.lock().unwrap_or_else(|p| p.into_inner());
        (self.current.load_full(), revision.revision)
    }

    fn replace(
        &self,
        mut snapshot: Snapshot,
        body: &AtomicBool,
        sample_clock: bool,
        final_body: bool,
    ) -> Option<bool> {
        let (base, revision) = self.capture();
        snapshot.active_model = base.snapshot.active_model.clone();
        snapshot.active_model_revision = base.snapshot.active_model_revision;
        let mut clock = base.clock;
        if sample_clock {
            SourceClock::observe(&mut clock, snapshot.sampled_at, Instant::now());
        }
        // A full snapshot over a body this client kept shares every item that
        // did not change, so the interface keeps what it prepared from them.
        let mut lineage = append::Lineage::default();
        if base.resident {
            lineage = base.lineage.clone();
            lineage.adopt(&base.snapshot, &mut snapshot);
        }
        let full = Publication::resident(snapshot, clock, lineage, base.source_thread.clone());
        let metadata = full
            .hidden
            .as_ref()
            .expect("resident publication has ready metadata")
            .clone();
        #[cfg(test)]
        tests::pause_before_replacement(self as *const Self as usize);
        self.publish(&base, revision, body, Some(full), metadata, final_body)
    }

    fn active_model(
        &self,
        revision: u64,
        model: Option<super::ActiveModel>,
        body: &AtomicBool,
    ) -> bool {
        loop {
            let (base, policy_revision) = self.capture();
            if revision <= base.snapshot.active_model_revision {
                return false;
            }
            let mut snapshot = (*base.snapshot).clone();
            snapshot.active_model = model.clone();
            snapshot.active_model_revision = revision;
            let next = if base.resident {
                Publication::resident(
                    snapshot,
                    base.clock,
                    base.lineage.clone(),
                    base.source_thread.clone(),
                )
            } else {
                Publication::owned(
                    snapshot,
                    base.clock,
                    false,
                    append::Lineage::default(),
                    None,
                    base.source_thread.clone(),
                )
            };
            let metadata = next.hidden.as_ref().unwrap_or(&next).clone();
            let full = base.resident.then_some(next);
            if self
                .publish(&base, policy_revision, body, full, metadata, false)
                .is_some()
            {
                return true;
            }
        }
    }

    /// The connection reader is the only source writer; visibility is a second
    /// writer. A hide (even followed by show) invalidates any derived body.
    /// Visibility preserves generation/clock, so a validated metadata fallback
    /// can still advance controls. A different source base requires resync.
    fn publish(
        &self,
        base: &Arc<Publication>,
        revision: u64,
        body: &AtomicBool,
        mut full: Option<Arc<Publication>>,
        metadata: Arc<Publication>,
        final_body: bool,
    ) -> Option<bool> {
        let (old, current, result) = {
            let current_revision = self.commit.lock().unwrap_or_else(|p| p.into_inner());
            let current = self.current.load_full();
            if !final_body && current.snapshot.generation != base.snapshot.generation {
                (None, current, None)
            } else {
                // A final body is the cold kept-card fallback after ordinary
                // hiding. Only an explicit handoff to an already readable
                // frozen projection relinquishes that fallback. Final control
                // and identity metadata remains authoritative in either mode.
                let resident = full.is_some()
                    && current_revision.body_owner == BodyOwner::Client
                    && (final_body
                        || (current_revision.revision == revision
                            && Arc::ptr_eq(base, &current)
                            && body.load(Ordering::Acquire)));
                let next = if resident {
                    full.take().unwrap()
                } else {
                    metadata
                };
                let old = self.current.swap(next);
                (Some(old), current, Some(resident))
            }
        };
        // ArcSwap can retire the last owner of a large old transcript. Do not
        // let that destruction, or an unused proposal's, run under the gate.
        drop(old);
        drop(current);
        result
    }
}

// Keep the public ClientHandle/Arc API unchanged. The private payload can move
// as one owner, including its installed body, even after both threads settled.
struct Inner {
    owned: Option<Box<RetiredClient>>,
    retirement: Arc<ClientRetirement>,
}

struct InnerPayload {
    id: TerminalId,
    session: Session,
    upgrade_recovery: Option<UpgradeRecovery>,
    /// The stranded card this handle's daemon-prepared successor replaces.
    resumed_from: Option<Session>,
    proof: HostSessionProof,
    wire: Arc<Mutex<Wire>>,
    cancel: UnixStream,
    publication: Arc<Publications>,
    body_requested: Arc<AtomicBool>,
    // First-prompt receipt evidence survives body eviction, without retaining
    // user text. This is scoped to this exact authenticated connection.
    user_item_seen: Arc<AtomicBool>,
    prompt_accepted: Arc<AtomicBool>,
    activity: Arc<Mutex<ActivityObservation>>,
    observed: Arc<Mutex<OutputObservation>>,
    account_usage: Arc<Mutex<AccountUsage>>,
    limit: Arc<Mutex<Option<crate::agent_execution::directory::UsageLimit>>>,
    agent_addresses: Arc<Mutex<AgentAddresses>>,
    schedule: Arc<Mutex<ScheduleObservation>>,
    next: Arc<AtomicU64>,
    alive: Arc<AtomicBool>,
    visible: Arc<AtomicBool>,
    wake: Arc<dyn Fn(Wake) + Send + Sync>,
    reader: Mutex<Option<JoinHandle<()>>>,
    pending: Pending,
    file_pending: FilePending,
    text_copy_pending: TextCopyPending,
    text_copies: AtomicUsize,
    /// Wakes the worker that tells the daemon this window's visibility and
    /// whether it holds follow-ups, as `presence` says which changed.
    visibility_tx: crossbeam_channel::Sender<()>,
    visibility_worker: Mutex<Option<JoinHandle<()>>>,
    presence: Arc<Presence>,
    #[cfg(any(test, feature = "test-support"))]
    retirement_complete: Option<std::sync::mpsc::Sender<std::thread::ThreadId>>,
}

/// What the visibility worker has yet to tell the daemon. Both are
/// replaceable state, so only the latest of each is sent.
#[derive(Default)]
struct Presence {
    /// Whether visibility changed since the worker last sent it.
    visibility: AtomicBool,
    /// Whether the window holds follow-ups the person wrote for the chat's
    /// next turn, which the daemon's courier lets go first.
    holds_followups: AtomicBool,
}

impl Inner {
    fn new(payload: InnerPayload, retirement: Arc<ClientRetirement>) -> Self {
        Self {
            owned: Some(Box::new(RetiredClient {
                payload,
                next: None,
            })),
            retirement,
        }
    }
}

impl std::ops::Deref for Inner {
    type Target = InnerPayload;

    fn deref(&self) -> &Self::Target {
        &self.owned.as_ref().expect("held until Inner::drop").payload
    }
}

impl std::ops::DerefMut for Inner {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.owned.as_mut().expect("held until Inner::drop").payload
    }
}

struct RetiredClient {
    payload: InnerPayload,
    next: Option<RetirementJob>,
}

impl RetiredClient {
    fn ready(&mut self) -> bool {
        self.payload
            .reader
            .get_mut()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .is_none_or(JoinHandle::is_finished)
            && self
                .payload
                .visibility_worker
                .get_mut()
                .unwrap_or_else(|p| p.into_inner())
                .as_ref()
                .is_none_or(JoinHandle::is_finished)
    }

    fn finish(mut self: Box<Self>) {
        debug_assert!(self.next.is_none());
        debug_assert!(self.ready());
        if let Some(reader) = self
            .payload
            .reader
            .get_mut()
            .unwrap_or_else(|p| p.into_inner())
            .take()
        {
            let _ = reader.join();
        }
        if let Some(worker) = self
            .payload
            .visibility_worker
            .get_mut()
            .unwrap_or_else(|p| p.into_inner())
            .take()
        {
            let _ = worker.join();
        }
        let id = self.payload.id;
        #[cfg(any(test, feature = "test-support"))]
        let completed = self.payload.retirement_complete.take();
        // Actual publication, codec scratch, pending replies, session metadata
        // and callback ownership all leave the event thread together.
        drop(self);
        tracing::trace!(target: "cagents::memory", process_id = std::process::id(), owner = "chat_client", chat_id = %id,
            released = true, resident_bytes = 0usize);
        #[cfg(any(test, feature = "test-support"))]
        if let Some(completed) = completed {
            let _ = completed.send(std::thread::current().id());
        }
    }
}

enum RetirementJob {
    Client(Box<RetiredClient>),
    Publication(Box<RetiredPublication>),
}

impl RetirementJob {
    fn next_mut(&mut self) -> &mut Option<Self> {
        match self {
            Self::Client(client) => &mut client.next,
            Self::Publication(publication) => &mut publication.next,
        }
    }

    fn ready(&mut self) -> bool {
        match self {
            Self::Client(client) => client.ready(),
            Self::Publication(_) => true,
        }
    }

    fn finish(self) {
        match self {
            Self::Client(client) => client.finish(),
            Self::Publication(publication) => publication.finish(),
        }
    }
}

/// One process-owned worker, separate from the parser/presentation FIFO. Each
/// admitted client and constructed publication already owns its intrusive node;
/// Drop allocates no queue node and never starts a thread. Outstanding client
/// and publication retirements have no fixed global byte cap. Never join an
/// unfinished client here.
struct ClientRetirement {
    incoming: Mutex<Option<RetirementJob>>,
    wake: std::sync::Condvar,
    worker: Mutex<Option<JoinHandle<()>>>,
}

/// Only a successful process owner is cached. An OS thread-spawn error must
/// refuse this admission without permanently poisoning later chat attempts.
struct ClientRetirementInitializer {
    owner: std::sync::OnceLock<Arc<ClientRetirement>>,
    initialize: Mutex<()>,
}

impl ClientRetirementInitializer {
    const fn new() -> Self {
        Self {
            owner: std::sync::OnceLock::new(),
            initialize: Mutex::new(()),
        }
    }

    fn get_or_start(
        &self,
        start: impl FnOnce() -> Result<Arc<ClientRetirement>, String>,
    ) -> Result<Arc<ClientRetirement>, String> {
        if let Some(owner) = self.owner.get() {
            return Ok(owner.clone());
        }
        let _initializing = self.initialize.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(owner) = self.owner.get() {
            return Ok(owner.clone());
        }
        let owner = start()?;
        // This is the sole setter, serialized by initialize. Failure leaves
        // OnceLock empty; concurrent admissions can never start duplicate owners.
        assert!(
            self.owner.set(owner.clone()).is_ok(),
            "serialized retirement initialization"
        );
        Ok(owner)
    }
}

impl ClientRetirement {
    fn shared() -> Result<Arc<Self>, String> {
        static OWNER: ClientRetirementInitializer = ClientRetirementInitializer::new();
        OWNER.get_or_start(|| {
            Self::start_with(|worker| {
                thread::Builder::new()
                    .name("chat-client-retire".into())
                    .spawn(worker)
            })
        })
    }

    fn for_client(id: TerminalId) -> Result<Arc<Self>, String> {
        #[cfg(test)]
        if tests::fail_retirement_start(id) {
            return Self::start_with(|_| {
                Err(io::Error::other("fixture retirement worker startup failed"))
            });
        }
        #[cfg(not(test))]
        let _ = id;
        Self::shared()
    }

    fn start_with(
        spawn: impl FnOnce(Box<dyn FnOnce() + Send>) -> io::Result<JoinHandle<()>>,
    ) -> Result<Arc<Self>, String> {
        let owner = Arc::new(Self {
            incoming: Mutex::new(None),
            wake: std::sync::Condvar::new(),
            worker: Mutex::new(None),
        });
        let running = owner.clone();
        // No client payload or connection thread has been admitted yet. A spawn
        // failure drops only this empty startup state and returns a real error.
        let worker = spawn(Box::new(move || running.run())).map_err(|error| error.to_string())?;
        *owner.worker.lock().unwrap_or_else(|p| p.into_inner()) = Some(worker);
        Ok(owner)
    }

    fn enqueue(&self, mut retired: RetirementJob) {
        let mut incoming = self.incoming.lock().unwrap_or_else(|p| p.into_inner());
        *retired.next_mut() = incoming.take();
        *incoming = Some(retired);
        drop(incoming);
        self.wake.notify_one();
    }

    fn run(&self) {
        let mut waiting = None;
        loop {
            let incoming = {
                let mut incoming = self.incoming.lock().unwrap_or_else(|p| p.into_inner());
                while incoming.is_none() && waiting.is_none() {
                    incoming = self.wake.wait(incoming).unwrap_or_else(|p| p.into_inner());
                }
                incoming.take()
            };
            // Both lists are owned only by this worker. No scan, join, trace or
            // payload destruction holds the short UI handoff mutex.
            for mut list in [incoming, waiting.take()] {
                while let Some(mut retired) = list {
                    list = retired.next_mut().take();
                    if retired.ready() {
                        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            retired.finish()
                        }))
                        .is_err()
                        {
                            // Each node is unlinked first: an ordinary payload
                            // destructor panic cannot drop or strand later jobs.
                            // Rust abort/double-panic behavior is unchanged.
                            tracing::error!("chat client retirement payload panicked");
                        }
                    } else {
                        *retired.next_mut() = waiting.take();
                        waiting = Some(retired);
                    }
                }
            }
            if waiting.is_some() {
                let incoming = self.incoming.lock().unwrap_or_else(|p| p.into_inner());
                if incoming.is_none() {
                    drop(
                        self.wake
                            .wait_timeout(incoming, Duration::from_millis(10))
                            .unwrap_or_else(|p| p.into_inner()),
                    );
                }
            }
        }
    }
}

#[derive(Default)]
struct OutputObservation {
    epoch: u64,
    pending: bool,
}

impl OutputObservation {
    fn observe(&mut self, epoch: u64) -> bool {
        if epoch != self.epoch {
            return false;
        }
        !std::mem::replace(&mut self.pending, true)
    }

    fn begin_acknowledgement(&mut self) -> u64 {
        self.epoch = self
            .epoch
            .checked_add(1)
            .expect("chat observation epoch exhausted");
        self.pending = false;
        self.epoch
    }

    fn take(&mut self) -> bool {
        std::mem::take(&mut self.pending)
    }
}

/// Account reports not yet taken by the surface, oldest first.
///
/// They are kept rather than coalesced to the newest, because a Codex update
/// names only the bucket that moved and the next may name another. The bound
/// only matters to a surface that stopped taking them, and drops the oldest.
#[derive(Default)]
struct AccountUsage {
    reports: VecDeque<(LiveReport, u64)>,
}

impl AccountUsage {
    const LIMIT: usize = 32;

    /// Queues a report, and says whether the surface has to be woken for it:
    /// only the first since the surface last took them.
    fn push(&mut self, report: LiveReport, observed_at: u64) -> bool {
        if self.reports.len() == Self::LIMIT {
            self.reports.pop_front();
        }
        self.reports.push_back((report, observed_at));
        self.reports.len() == 1
    }
}

/// The latest outline of what the provider will run by itself, by the
/// snapshot generation it was sampled at. Its generations are its own: an
/// activity edge and a schedule edge are coalesced apart.
#[derive(Default)]
struct ScheduleObservation {
    generation: u64,
    schedule: super::Schedule,
}

impl ScheduleObservation {
    fn new(generation: u64, schedule: super::Schedule) -> Self {
        Self {
            generation,
            schedule,
        }
    }

    /// Keeps `schedule` unless an observation from a later generation is
    /// already held. Returns whether what is held changed.
    fn observe(&mut self, generation: u64, schedule: super::Schedule) -> bool {
        if generation < self.generation {
            return false;
        }
        self.generation = generation;
        if self.schedule == schedule {
            return false;
        }
        self.schedule = schedule;
        true
    }
}

struct ActivityObservation {
    generation: u64,
    state: ActivityState,
    pending: bool,
}

impl ActivityObservation {
    fn observe(&mut self, generation: u64, state: ActivityState) -> bool {
        if generation < self.generation {
            return false;
        }
        self.generation = generation;
        if self.state == state {
            return false;
        }
        self.state = state;
        !std::mem::replace(&mut self.pending, true)
    }

    fn take(&mut self) -> ActivityState {
        self.pending = false;
        self.state
    }
}
fn transmit(
    wire: &Mutex<Wire>,
    proof: &HostSessionProof,
    id: u64,
    request: ClientRequest,
) -> Result<(), String> {
    let mut wire = wire.lock().unwrap_or_else(|p| p.into_inner());
    write_request(&mut wire, proof, id, request)
}
/// Send a presentation read if the daemon was last told the chat is
/// visible; otherwise the visible frame still to come makes the daemon
/// announce a change, which reads then. A sent read is returned as its
/// [`SentRead`].
fn transmit_read(
    wire: &Mutex<Wire>,
    proof: &HostSessionProof,
    id: u64,
    request: ClientRequest,
) -> Result<Option<SentRead>, String> {
    let mut wire = wire.lock().unwrap_or_else(|p| p.into_inner());
    if !wire.announced {
        return Ok(None);
    }
    let hidings = wire.hidings;
    write_request(&mut wire, proof, id, request).map(|()| Some(SentRead { id, hidings }))
}
/// A presentation read on the wire: its request id, and how many hidden
/// frames had been sent before it.
#[derive(Clone, Copy)]
struct SentRead {
    id: u64,
    hidings: u64,
}
impl SentRead {
    /// Whether `error`, answering `request`, is the daemon refusing this read
    /// because a hide sent after it arrived first. Showing the chat again
    /// makes the daemon announce a change, so the read is simply made again.
    fn overtaken(
        self,
        request: Option<u64>,
        error: &ipc::ProtocolError,
        wire: &Mutex<Wire>,
    ) -> bool {
        request == Some(self.id)
            && error.code == ipc::ProtocolErrorCode::InvalidRequest
            && wire.lock().unwrap_or_else(|p| p.into_inner()).hidings != self.hidings
    }
}
fn write_request(
    wire: &mut Wire,
    proof: &HostSessionProof,
    id: u64,
    request: ClientRequest,
) -> Result<(), String> {
    let visibility = match &request {
        ClientRequest::ChatVisibility { visible, .. } => Some(*visible),
        _ => None,
    };
    let hidden = visibility == Some(false);
    let Wire {
        stream,
        codec,
        body_requested,
        announced,
        hidings,
    } = wire;
    codec
        .write(
            stream,
            &ClientEnvelope {
                version: PROTOCOL_VERSION,
                request_id: id,
                proof: Some(proof.clone()),
                request,
            },
        )
        .map_err(|e| e.to_string())?;
    if let Some(visible) = visibility {
        *announced = visible;
    }
    if hidden {
        *hidings += 1;
    }
    if hidden || !body_requested.load(Ordering::Acquire) {
        codec.release_spare();
    }
    Ok(())
}
fn text_copy_remaining(deadline: Instant) -> Result<Duration, String> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|remaining| !remaining.is_zero())
        .ok_or_else(|| "Text copy request timed out".into())
}

/// Bound waiting for the shared writer as well as every partial socket write.
/// A failed frame must close the connection so later writes cannot continue it.
fn transmit_text_copy(
    wire: &Mutex<Wire>,
    proof: &HostSessionProof,
    id: u64,
    request: ClientRequest,
    deadline: Instant,
) -> Result<(), String> {
    let mut wire = loop {
        text_copy_remaining(deadline)?;
        match wire.try_lock() {
            Ok(wire) => break wire,
            Err(std::sync::TryLockError::Poisoned(poisoned)) => break poisoned.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => {
                thread::sleep(text_copy_remaining(deadline)?.min(Duration::from_millis(1)));
            }
        }
    };
    struct DeadlineWriter<'a> {
        stream: &'a mut UnixStream,
        deadline: Instant,
    }
    impl io::Write for DeadlineWriter<'_> {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            let remaining = text_copy_remaining(self.deadline)
                .map_err(|message| io::Error::new(io::ErrorKind::TimedOut, message))?;
            self.stream.set_write_timeout(Some(remaining))?;
            io::Write::write(self.stream, bytes)
        }
        fn flush(&mut self) -> io::Result<()> {
            io::Write::flush(self.stream)
        }
    }
    let Wire { stream, codec, .. } = &mut *wire;
    let previous_timeout = stream.write_timeout().map_err(|error| error.to_string())?;
    let result = codec
        .write(
            &mut DeadlineWriter { stream, deadline },
            &ClientEnvelope {
                version: PROTOCOL_VERSION,
                request_id: id,
                proof: Some(proof.clone()),
                request,
            },
        )
        .map_err(|error| error.to_string());
    let restored = stream
        .set_write_timeout(previous_timeout)
        .map_err(|error| error.to_string());
    if result.is_err() || restored.is_err() {
        let _ = stream.shutdown(Shutdown::Both);
    }
    result.and(restored)
}

fn text_copy_response(
    chat: TerminalId,
    message: ServerMessage,
) -> Result<super::TextCopyPage, String> {
    match message {
        ServerMessage::Response {
            response: ServerResponse::ChatTextCopy { chat_id, page },
        } if chat_id == chat => Ok(page),
        ServerMessage::Error(error) if super::failure::cache_read::interrupted(&error.message) => {
            Err("Copy stopped when the chat view changed. Try copying again.".into())
        }
        ServerMessage::Error(error) => Err(error.message),
        _ => Err("Unexpected text copy reply".into()),
    }
}

fn text_copy_page_end(
    source: &super::TextCopySource,
    offset: u64,
    page: &super::TextCopyPage,
) -> Result<u64, String> {
    if page.source != *source || page.offset != offset {
        return Err("Text copy source or page offset changed".into());
    }
    let bytes = page.text.len();
    let end = page
        .offset
        .checked_add(bytes as u64)
        .ok_or("Text copy page overflow")?;
    if bytes > super::TEXT_COPY_PAGE_BYTES
        || end > source.bytes
        || page.done != (end == source.bytes)
        || (!page.done && bytes == 0)
    {
        return Err("Invalid text copy page length or completion marker".into());
    }
    Ok(end)
}

enum HandshakeError {
    Protocol(ipc::ProtocolError),
    /// No response from a different proof can attach. Only its well-framed
    /// explicit refusal can describe why an initial hard target was rejected.
    ProofChanged(Option<ipc::ProtocolError>),
    /// The daemon took the connection but its answer did not arrive before the
    /// read timeout.
    Unanswered(String),
    Transport(String),
}
impl From<String> for HandshakeError {
    fn from(message: String) -> Self {
        Self::Transport(message)
    }
}
impl From<&str> for HandshakeError {
    fn from(message: &str) -> Self {
        Self::Transport(message.into())
    }
}
fn receive(
    stream: &mut UnixStream,
    codec: &mut FrameCodec,
    request_id: u64,
    proof: Option<&HostSessionProof>,
    timeout: Duration,
) -> Result<ServerResponse, String> {
    receive_handshake(stream, codec, request_id, proof, timeout)
        .map_err(HandshakeError::into_message)
}

impl HandshakeError {
    fn into_message(self) -> String {
        match self {
            Self::Protocol(error) => error.message,
            Self::ProofChanged(_) => "Daemon proof changed".into(),
            Self::Unanswered(message) | Self::Transport(message) => message,
        }
    }

    fn into_start_failure(self) -> StartFailure {
        match self {
            Self::Protocol(error) => start_failure(error),
            Self::ProofChanged(error) => StartFailure::retry(
                error.map_or_else(|| "Daemon proof changed".into(), |error| error.message),
            ),
            Self::Unanswered(message) | Self::Transport(message) => StartFailure::retry(message),
        }
    }
}
fn receive_start(
    stream: &mut UnixStream,
    codec: &mut FrameCodec,
    request_id: u64,
    proof: Option<&HostSessionProof>,
) -> Result<ServerResponse, StartFailure> {
    receive_start_with_timeout(stream, codec, request_id, proof, CHAT_ATTACH_TIMEOUT)
}

fn receive_start_with_timeout(
    stream: &mut UnixStream,
    codec: &mut FrameCodec,
    request_id: u64,
    proof: Option<&HostSessionProof>,
    timeout: Duration,
) -> Result<ServerResponse, StartFailure> {
    receive_handshake(stream, codec, request_id, proof, timeout)
        .map_err(HandshakeError::into_start_failure)
}

/// Resolve against the daemon that authenticated this connection. An
/// existing-only lookup has no fallback to the request that can restart Codex.
fn send_upgrade_chat(
    stream: &mut UnixStream,
    codec: &mut FrameCodec,
    request_id: u64,
    proof: &HostSessionProof,
    source: Session,
    existing_only: bool,
    can_resolve_existing: bool,
) -> Result<(), StartFailure> {
    use ipc::named::{NamedEnvelope, ResolveExistingChat};

    if existing_only {
        if !can_resolve_existing {
            return Err(StartFailure::retry(
                "Update this device's daemon to rejoin this saved conversation without restarting it.",
            ));
        }
        let request = NamedEnvelope::new(
            PROTOCOL_VERSION,
            request_id,
            proof.clone(),
            ResolveExistingChat::CAPABILITY,
            ResolveExistingChat { source },
        )
        .map_err(|error| error.to_string())?;
        codec.write(stream, &request.wire())
    } else {
        codec.write(
            stream,
            &ClientEnvelope {
                version: PROTOCOL_VERSION,
                request_id,
                proof: Some(proof.clone()),
                request: ClientRequest::ResolveUpgradeChat { source },
            },
        )
    }
    .map_err(|error| error.to_string().into())
}

fn receive_upgrade_chat(
    stream: &mut UnixStream,
    codec: &mut FrameCodec,
    request_id: u64,
    proof: &HostSessionProof,
    existing_only: bool,
) -> Result<ServerResponse, StartFailure> {
    let response = if existing_only {
        receive_handshake_decoding(
            stream,
            codec,
            request_id,
            Some(proof),
            CHAT_ATTACH_TIMEOUT,
            |bytes| {
                read_named_chat_reply::<ipc::named::ResolveExistingChat>(
                    bytes,
                    request_id,
                    |session| ServerResponse::UpgradeChatResolved { session },
                )
            },
        )
    } else {
        receive_handshake(stream, codec, request_id, Some(proof), CHAT_ATTACH_TIMEOUT)
    };
    // A missing owner means the daemon verified a saved chat that needs an
    // explicit reopen.
    response.map_err(|error| match error {
        HandshakeError::Protocol(error)
            if error.code == ipc::ProtocolErrorCode::TerminalNotFound && error.retryable =>
        {
            StartFailure {
                message: error.message,
                recovery: super::Recovery::DaemonLost,
            }
        }
        error => error.into_start_failure(),
    })
}
#[cfg(test)]
fn receive_connect(
    stream: &mut UnixStream,
    codec: &mut FrameCodec,
    request_id: u64,
    expected: Option<&HostSessionProof>,
) -> Result<ServerResponse, StartFailure> {
    receive_handshake(stream, codec, request_id, expected, CHAT_ATTACH_TIMEOUT)
        .map_err(|error| connect_failure(error, expected.is_some()))
}
/// Why a native chat connection could not be opened, for a start whose
/// `Connect` named the daemon it `expected`, or none.
fn connect_failure(error: HandshakeError, expected: bool) -> StartFailure {
    match error {
        HandshakeError::Protocol(error) | HandshakeError::ProofChanged(Some(error)) => {
            start_failure(error)
        }
        HandshakeError::ProofChanged(None) if expected => StartFailure {
            message: "Daemon proof changed".into(),
            recovery: super::Recovery::Blocked,
        },
        HandshakeError::ProofChanged(None) => StartFailure::retry("Daemon proof changed"),
        HandshakeError::Unanswered(message) | HandshakeError::Transport(message) => {
            StartFailure::retry(message)
        }
    }
}
/// An attach-only restore whose connection failed before its request was
/// written. A connection that closed or a handshake nobody answered reached
/// no daemon to ask, which says nothing of the conversation: the daemon, or
/// the device that hosts it, is out of reach for now, or the device has no
/// daemon running.
fn attach_unasked(endpoint: DeviceEndpoint, error: HandshakeError, expected: bool) -> StartFailure {
    match error {
        HandshakeError::Unanswered(message) => StartFailure {
            message,
            recovery: super::Recovery::Unresponsive,
        },
        HandshakeError::Transport(message) => unreached(endpoint, message),
        error => connect_failure(error, expected),
    }
}
/// An attach-only restore that reached no daemon at `endpoint`. A device's
/// no-start bridge that reached the device and found no daemon running there
/// says so, since that isn't an outage to wait out.
fn unreached(endpoint: DeviceEndpoint, message: String) -> StartFailure {
    if endpoint.existing_daemon_missing() {
        StartFailure {
            message: "The device is reachable, but its cagents daemon isn't running, so there was nothing to rejoin and nothing was started there.".into(),
            recovery: super::Recovery::DaemonStopped,
        }
    } else {
        StartFailure {
            message,
            recovery: super::Recovery::Unreached,
        }
    }
}
/// An account switch whose connection failed before its request was
/// written. Nothing was asked of the daemon, so the conversation it would
/// have moved is untouched whatever the cause, as with [`switch_unadmitted`]
/// for the readiness check before it.
fn switch_unasked(error: HandshakeError) -> StartFailure {
    let (message, recovery) = match error {
        HandshakeError::Protocol(error) | HandshakeError::ProofChanged(Some(error))
            if error.is_daemon_busy() =>
        {
            (error.message, super::Recovery::Busy)
        }
        HandshakeError::Protocol(error) | HandshakeError::ProofChanged(Some(error))
            if error.code == ipc::ProtocolErrorCode::UnsupportedVersion =>
        {
            (error.message, super::Recovery::Unreached)
        }
        HandshakeError::Protocol(error) | HandshakeError::ProofChanged(Some(error)) => {
            (error.message, super::Recovery::NotAdmitted)
        }
        HandshakeError::ProofChanged(None) => {
            ("Daemon proof changed".into(), super::Recovery::Unreached)
        }
        HandshakeError::Unanswered(message) => (message, super::Recovery::Unresponsive),
        HandshakeError::Transport(message) => (message, super::Recovery::Unreached),
    };
    StartFailure { message, recovery }
}
/// Lets the person take back the send that started an automatic account
/// switch while the switch waits for the daemon.
///
/// Until the switch's request is written, cancelling keeps it from being
/// written at all. Once it is written, cancelling closes the connection's
/// write side: the daemon withdraws a switch still waiting for admission and
/// refuses it as [`super::Recovery::NotAdmitted`] over the read side, which
/// stays open, while a switch it had already admitted finishes and is
/// answered as usual on a connection that then closes.
#[derive(Clone, Debug, Default)]
pub struct SwitchCancel(Arc<Mutex<SwitchRequest>>);

#[derive(Debug, Default)]
struct SwitchRequest {
    cancelled: bool,
    /// The switch's connection, from just before its request is written
    /// until its answer is read.
    asked: Option<UnixStream>,
    answered: bool,
}

/// How far a switch had gone when the person cancelled it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cancelled {
    /// Nothing was asked of the daemon, and nothing will be.
    BeforeAsking,
    /// The daemon was asked. Its answer says whether the switch was
    /// withdrawn in time; a switch that went ahead arrives on a connection
    /// that can no longer send.
    WhileWaiting,
    /// The daemon had already answered; its answer stands.
    AfterAnswer,
}

impl SwitchCancel {
    pub fn cancel(&self) -> Cancelled {
        let mut request = self.0.lock().unwrap_or_else(|p| p.into_inner());
        let first = !std::mem::replace(&mut request.cancelled, true);
        if request.answered {
            Cancelled::AfterAnswer
        } else if let Some(stream) = &request.asked {
            if first {
                // Only the write side: the answer is still to be read.
                let _ = stream.shutdown(Shutdown::Write);
            }
            Cancelled::WhileWaiting
        } else {
            Cancelled::BeforeAsking
        }
    }

    /// Records that the switch's request is about to be written on `stream`,
    /// unless it was cancelled first. The returned guard records the answer
    /// once dropped, after which cancelling leaves the connection alone.
    fn ask(&self, stream: &UnixStream) -> Result<SwitchAsked<'_>, StartFailure> {
        let mut request = self.0.lock().unwrap_or_else(|p| p.into_inner());
        if request.cancelled {
            return Err(switch_withdrawn());
        }
        request.asked = Some(stream.try_clone().map_err(|error| StartFailure {
            message: error.to_string(),
            recovery: super::Recovery::NotAdmitted,
        })?);
        Ok(SwitchAsked(self))
    }

    fn cancelled(&self) -> bool {
        self.0.lock().unwrap_or_else(|p| p.into_inner()).cancelled
    }

    /// Plays the switch's request having been written on `stream`, and, with
    /// `answered`, its answer having been read, for a window's tests that
    /// answer the switch themselves.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn reached_for_test(&self, stream: &UnixStream, answered: bool) {
        let asked = self.ask(stream).expect("the switch was not cancelled");
        if !answered {
            std::mem::forget(asked);
        }
    }
}

struct SwitchAsked<'a>(&'a SwitchCancel);

impl Drop for SwitchAsked<'_> {
    fn drop(&mut self) {
        let mut request = self.0.0.lock().unwrap_or_else(|p| p.into_inner());
        request.asked = None;
        request.answered = true;
    }
}

/// A switch cancelled before anything was asked of the daemon.
fn switch_withdrawn() -> StartFailure {
    StartFailure {
        message: "The send was cancelled before the account changed.".into(),
        recovery: super::Recovery::NotAdmitted,
    }
}

/// Opens a native chat connection with its `Connect` handshake, and returns
/// the daemon's proof. No request has been written yet when this fails.
fn connect_handshake(
    stream: &mut UnixStream,
    codec: &mut FrameCodec,
    expected: Option<&HostSessionProof>,
    timeout: Duration,
) -> Result<(HostSessionProof, bool), HandshakeError> {
    use ipc::capabilities::{Capabilities, Capability, Hello};
    use ipc::named::ResolveExistingChat;

    let remote = crate::device::remote_handshake(stream);
    if let Some(remote) = &remote {
        remote.admit().map_err(|error| {
            HandshakeError::Protocol(ipc::ProtocolError::new(
                ipc::ProtocolErrorCode::PermissionDenied,
                error.to_string(),
                false,
            ))
        })?;
    }
    let local = remote
        .is_none()
        .then(|| crate::device::local_handshake(stream))
        .flatten();
    let mut capabilities = Capabilities::only(ResolveExistingChat::CAPABILITY);
    if remote.is_some() || local.is_some() {
        capabilities = capabilities.with(Capability::DeviceIdentity);
    }
    let connect = ClientEnvelope {
        version: PROTOCOL_VERSION,
        request_id: 1,
        proof: None,
        request: ClientRequest::Connect {
            expected_host: expected.cloned(),
            resume: Vec::new(),
        },
    };
    let expected_id = remote.as_ref().and_then(|remote| remote.expected_id());
    codec
        .write(
            &mut DeadlineWriter::new(stream, Instant::now() + CHAT_IO_TIMEOUT),
            &capabilities.with_device_id(connect, expected_id),
        )
        .map_err(|e| e.to_string())?;
    let mut can_resolve_existing = false;
    let mut device_id = None;
    let response = receive_handshake_decoding(stream, codec, 1, expected, timeout, |bytes| {
        let hello = Hello::<ServerEnvelope>::decode(bytes)?;
        if remote.is_some()
            && let Err(error) = hello.capabilities
        {
            return Err(error.into());
        }
        let answered = hello.capabilities.ok().flatten().unwrap_or_default();
        device_id = hello
            .device_id
            .filter(|_| answered.contains(Capability::DeviceIdentity));
        can_resolve_existing = answered.contains(ResolveExistingChat::CAPABILITY);
        Ok(hello.envelope)
    })?;
    match response {
        ServerResponse::Connected { proof, .. } => {
            if let Some(remote) = remote {
                remote.verify(device_id).map_err(|error| {
                    HandshakeError::Protocol(ipc::ProtocolError::new(
                        ipc::ProtocolErrorCode::PermissionDenied,
                        error.to_string(),
                        false,
                    ))
                })?;
            } else if let Some(local) = local {
                local.record(device_id);
            }
            Ok((proof, can_resolve_existing))
        }
        _ => Err("Daemon did not complete native chat handshake".into()),
    }
}
/// Opens a native chat on `stream`, handshaking only a bare connection, and
/// returns the stream with the daemon's proof. A proven connection meets
/// `expected` as the daemon would have answered its `Connect`.
fn chat_handshake(
    stream: ChatStream,
    codec: &mut FrameCodec,
    expected: Option<&HostSessionProof>,
    intent: Intent,
) -> Result<(UnixStream, HostSessionProof, bool), HandshakeError> {
    let stream = match stream {
        ChatStream::Bare(stream) if intent == Intent::OpenHistory => {
            crate::control::ControlClient::from_stream_with_deadline(
                stream,
                Instant::now() + CHAT_ATTACH_TIMEOUT,
            )
            .map_err(|error| HandshakeError::Transport(error.to_string()))?
            .into()
        }
        stream => stream,
    };
    let (stream, proof, can_resolve_existing) = match stream {
        ChatStream::Bare(mut stream) => {
            let (proof, can_resolve_existing) =
                connect_handshake(&mut stream, codec, expected, CHAT_ATTACH_TIMEOUT)?;
            (stream, proof, can_resolve_existing)
        }
        ChatStream::Proven {
            stream,
            proof,
            can_open_history,
            can_resolve_existing,
        } => {
            if intent == Intent::OpenHistory && !can_open_history {
                return Err(
                    "Update this device's daemon to open this saved conversation read-only.".into(),
                );
            }
            if let Some(expected) = expected {
                ipc::validate_proof(Some(expected), &proof)
                    .map_err(|error| HandshakeError::ProofChanged(Some(error)))?;
            }
            (stream, proof, can_resolve_existing)
        }
    };
    set_chat_timeouts(&stream)?;
    Ok((stream, proof, can_resolve_existing))
}

fn read_history_attachment(
    bytes: &[u8],
    request_id: u64,
) -> Result<ServerEnvelope, ipc::FrameError> {
    use ipc::named::{ChatOpenHistory, ChatOpenHistoryReply};
    read_named_chat_reply::<ChatOpenHistory>(
        bytes,
        request_id,
        |ChatOpenHistoryReply { session, snapshot }| ServerResponse::ChatAttached {
            session,
            snapshot,
        },
    )
}

fn read_named_chat_reply<R: ipc::named::Operation>(
    bytes: &[u8],
    request_id: u64,
    response: impl FnOnce(R::Reply) -> ServerResponse,
) -> Result<ServerEnvelope, ipc::FrameError> {
    use ipc::named::Frame;
    match Frame::<ServerEnvelope>::decode(bytes)? {
        Frame::Named(reply)
            if reply.capability() == Some(R::CAPABILITY) && reply.request_id == request_id =>
        {
            let response = response(reply.decode_payload()?);
            Ok(ServerEnvelope {
                version: reply.version,
                request_id: Some(reply.request_id),
                proof: reply.proof,
                message: ServerMessage::Response { response },
            })
        }
        // The normal attach loop handles early chat updates and a correlated
        // refusal. A baseline attach success cannot prove this operation.
        Frame::Baseline(envelope)
            if !matches!(envelope.message, ServerMessage::Response { .. }) =>
        {
            Ok(envelope)
        }
        _ => Err(postcard::Error::DeserializeBadEncoding.into()),
    }
}

fn set_chat_timeouts(stream: &UnixStream) -> Result<(), String> {
    crate::descriptor::set_read_timeout_or_hangup(stream, Some(CHAT_ATTACH_TIMEOUT))
        .map_err(|e| e.to_string())?;
    crate::descriptor::set_write_timeout_or_hangup(stream, Some(CHAT_IO_TIMEOUT))
        .map_err(|e| e.to_string())
}

fn receive_handshake(
    stream: &mut UnixStream,
    codec: &mut FrameCodec,
    request_id: u64,
    proof: Option<&HostSessionProof>,
    timeout: Duration,
) -> Result<ServerResponse, HandshakeError> {
    receive_handshake_decoding(stream, codec, request_id, proof, timeout, |bytes| {
        Ok(postcard::from_bytes(bytes)?)
    })
}

fn receive_handshake_decoding(
    stream: &mut UnixStream,
    codec: &mut FrameCodec,
    request_id: u64,
    proof: Option<&HostSessionProof>,
    timeout: Duration,
    decode: impl FnOnce(&[u8]) -> Result<ServerEnvelope, ipc::FrameError>,
) -> Result<ServerResponse, HandshakeError> {
    #[cfg(feature = "ui")]
    let health_request = crate::daemon_health::begin();
    let frame = codec.read_decoding(
        &mut DeadlineReader::new(stream, Instant::now() + timeout),
        decode,
    );
    #[cfg(feature = "ui")]
    match &frame {
        Err(error) => crate::daemon_health::frame_with_budget(
            stream,
            Some(error),
            health_request,
            Some(timeout),
        ),
        Ok(None) => crate::daemon_health::disconnected(stream, health_request),
        _ => {}
    }
    let envelope: ServerEnvelope = frame
        .map_err(|error| {
            let unanswered = frame_timed_out(&error);
            let message = frame_read_error(error, timeout);
            if unanswered {
                HandshakeError::Unanswered(message)
            } else {
                HandshakeError::Transport(message)
            }
        })?
        .ok_or("Daemon disconnected")?;
    match validate_reply(&envelope, PROTOCOL_VERSION, request_id) {
        Ok(()) => {}
        Err(ReplyError::UnsupportedVersion { actual }) => {
            #[cfg(feature = "ui")]
            crate::daemon_health::incompatible_stream(stream, actual, health_request);
            #[cfg(not(feature = "ui"))]
            let _ = actual;
            return Err("Daemon version mismatch; use matched cagents executables".into());
        }
        Err(ReplyError::RequestIdMismatch { .. }) => {
            return Err("Unexpected daemon response ordering".into());
        }
        Err(ReplyError::IncompleteProof | ReplyError::ProofMismatch) => {
            return Err(HandshakeError::ProofChanged(None));
        }
    }
    if proof.is_some_and(|proof| proof != &envelope.proof) {
        return Err(HandshakeError::ProofChanged(match envelope.message {
            ServerMessage::Error(error) => Some(error),
            _ => None,
        }));
    }
    match envelope.message {
        ServerMessage::Response { response } => {
            #[cfg(feature = "ui")]
            crate::daemon_health::frame(stream, None, health_request);
            Ok(response)
        }
        ServerMessage::Error(error) => {
            #[cfg(feature = "ui")]
            crate::daemon_health::frame(stream, None, health_request);
            Err(HandshakeError::Protocol(error))
        }
        _ => Err("Unexpected daemon handshake frame".into()),
    }
}

/// The daemon's own native configuration, which is what a conversation with no
/// proven source terminal has to start from.
fn native_environment(session: &Session, standalone: bool) -> ipc::ChatExecutionEnvironment {
    let mut environment = if standalone && session.terminal.is_none() {
        crate::model::agent_recovery::fresh_native_environment(session.launch.provider, false)
    } else {
        BTreeMap::new()
    };
    session.launch.recipe.withhold_environment(&mut environment);
    ipc::ChatExecutionEnvironment(environment)
}

/// The saved descriptor can ask the daemon to prove an intentional Codex park.
/// Only the daemon can establish that the old writer stopped.
pub fn is_parked_codex_retry_source(session: &Session) -> bool {
    session.terminal.is_none()
        && matches!(
            session.native_continuity,
            super::NativeContinuity::Durable { .. }
        )
        && session.has_valid_native_continuity()
}

/// Works out how a saved card rejoins its conversation, and returns the request
/// that does it.
///
/// The saved proof names the daemon incarnation that was hosting the
/// conversation. An application update replaces the executables and restarts
/// the daemon, so after one every saved proof is stale by definition and an
/// exact attach can only be refused. Attaching is therefore conditional on the
/// live proof; the daemon's own upgrade checkpoint is the second chance; and
/// starting the provider again on the saved conversation id is the answer when
/// neither holds, because the conversation itself is on disk and the provider
/// is the thing that can read it back.
fn restore(
    stream: &mut UnixStream,
    codec: &mut FrameCodec,
    attach_request: &mut u64,
    proof: &HostSessionProof,
    mut session: Session,
    upgrade_recovery: &mut Option<(Session, Session)>,
    resumed_from: &mut Option<Session>,
    intent: Intent,
    can_resolve_existing: bool,
    resume_origin: Option<&ipc::PaneResumeOrigin>,
    wake: &dyn Fn(Wake),
) -> Result<ClientRequest, StartFailure> {
    let retry_explicit_start = intent == Intent::RetryStart;
    let existing_only = intent == Intent::RestoreExisting;
    if session.proof.as_ref() == Some(proof) && !retry_explicit_start {
        return Ok(ClientRequest::ChatAttach { session });
    }
    if retry_explicit_start && is_parked_codex_retry_source(&session) {
        if !session
            .proof
            .as_ref()
            .is_some_and(|prior| prior != proof && prior.boot_id == proof.boot_id)
        {
            return Err(
                "The background service cannot verify how Codex stopped. Your draft is kept."
                    .into(),
            );
        }
        let request_id = *attach_request;
        *attach_request += 1;
        send_upgrade_chat(
            stream,
            codec,
            request_id,
            proof,
            session.clone(),
            true,
            can_resolve_existing,
        )?;
        let reopened = match receive_upgrade_chat(stream, codec, request_id, proof, true) {
            Ok(ServerResponse::UpgradeChatResolved { session }) => session,
            // An older daemon's generic preparation can allocate a different
            // successor. Ask to reopen only when this daemon proved the stop.
            Err(failure) if failure.recovery == super::Recovery::DaemonLost => {
                match startup_request(
                    stream,
                    codec,
                    attach_request,
                    proof,
                    prepare_resume_request(session.clone(), resume_origin, false),
                )? {
                    ServerResponse::ChatResumePrepared { session } => session,
                    _ => {
                        return Err(
                            "The daemon did not prepare the saved Codex conversation.".into()
                        );
                    }
                }
            }
            Err(failure) => return Err(failure),
            Ok(_) => return Err("The daemon did not resolve the saved Codex conversation.".into()),
        };
        let mut expected = session.clone();
        expected.proof = Some(proof.clone());
        if reopened != expected {
            return Err("The daemon changed the saved Codex conversation during reopen.".into());
        }
        *upgrade_recovery = Some((session, reopened.clone()));
        return Ok(ClientRequest::ChatAttach { session: reopened });
    }
    if crate::upgrade::floor::load().is_ok_and(|ledger| {
        ledger
            .resume_source(&session)
            .is_some_and(|original| original.launch.session_id.is_none())
    }) {
        return Err(StartFailure::retry(
            "This conversation was stopped for the update before it recorded a conversation. Its saved pane is kept; start a fresh conversation from the pane.",
        ));
    }
    let mut refusal: Option<StartFailure> = None;
    if retry_explicit_start
        || !session
            .proof
            .as_ref()
            .is_some_and(HostSessionProof::is_complete)
    {
        // Shared panes can be published before their first attachment records
        // ownership. Recover the daemon's exact descriptor before considering
        // a restart; a missing presentation proof does not mean no writer exists.
        let inventory_deadline = Instant::now() + CHAT_ATTACH_TIMEOUT;
        let sessions = crate::terminal_ipc::ChatInventoryPage::collect(
            |request| {
                let request_id = *attach_request;
                *attach_request += 1;
                codec
                    .write(
                        &mut DeadlineWriter::new(
                            stream,
                            inventory_deadline.min(Instant::now() + CHAT_IO_TIMEOUT),
                        ),
                        &ClientEnvelope {
                            version: PROTOCOL_VERSION,
                            request_id,
                            proof: Some(proof.clone()),
                            request,
                        },
                    )
                    .map_err(|error| error.to_string())?;
                let remaining = inventory_deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(StartFailure::retry("Timed out reading the chat inventory"));
                }
                receive_start_with_timeout(stream, codec, request_id, Some(proof), remaining)
            },
            StartFailure::from,
        )?;
        set_chat_timeouts(stream)?;
        if let Some(hosted) = sessions.into_iter().find(|hosted| hosted.id == session.id) {
            if hosted.proof.as_ref() != Some(proof)
                || hosted.launch.provider != session.launch.provider
                || (hosted.launch.recipe != session.launch.recipe
                    && !session.resolved_to_owned_codex_listener(&hosted))
                || (session.launch.session_id.is_some()
                    && session.launch.session_id != hosted.launch.session_id)
            {
                return Err("The hosted chat does not match the exact saved conversation".into());
            }
            if retry_explicit_start && session.launch.provider == crate::agent::Provider::Claude {
                // A lost successful reply attaches the existing owner. A
                // genuinely failed named initialization may instead retain an
                // exact unfinished Close; only normal authenticated resume
                // preparation can finish it and return the original request.
                let request_id = *attach_request;
                *attach_request += 1;
                codec
                    .write(
                        stream,
                        &ClientEnvelope {
                            version: PROTOCOL_VERSION,
                            request_id,
                            proof: Some(proof.clone()),
                            request: prepare_resume_request(hosted.clone(), resume_origin, false),
                        },
                    )
                    .map_err(|error| error.to_string())?;
                let prepared = match receive_start(stream, codec, request_id, Some(proof))? {
                    ServerResponse::ChatResumePrepared { session } => session,
                    _ => {
                        return Err(
                            "The failed start did not receive exact resume preparation".into()
                        );
                    }
                };
                if prepared == hosted {
                    if hosted.is_saved_claude_history() {
                        if hosted != session {
                            return Err(
                                "The saved-history reader changed the explicit retry request"
                                    .into(),
                            );
                        }
                        let execution_environment = native_environment(&hosted, true);
                        return Ok(ClientRequest::ChatStart {
                            session: hosted,
                            source: None,
                            terminate_source: false,
                            execution_environment,
                        });
                    }
                    return Ok(ClientRequest::ChatAttach { session: hosted });
                }
                if prepared == session {
                    let execution_environment = native_environment(&prepared, true);
                    return Ok(ClientRequest::ChatStart {
                        session: prepared,
                        source: None,
                        terminate_source: false,
                        execution_environment,
                    });
                }
                return Err("Resume preparation changed the exact failed-start request".into());
            }
            return Ok(ClientRequest::ChatAttach { session: hosted });
        }
    }
    if session
        .proof
        .as_ref()
        .is_some_and(HostSessionProof::is_complete)
    {
        let request_id = *attach_request;
        *attach_request += 1;
        send_upgrade_chat(
            stream,
            codec,
            request_id,
            proof,
            session.clone(),
            existing_only,
            can_resolve_existing,
        )?;
        match receive_upgrade_chat(stream, codec, request_id, proof, existing_only) {
            Ok(ServerResponse::UpgradeChatResolved { session: restored })
                if restored.id == session.id
                    && restored.proof.as_ref() == Some(proof)
                    && restored.launch.provider == session.launch.provider =>
            {
                if retry_explicit_start && restored.is_saved_claude_history() {
                    if restored != session {
                        return Err(
                            "The saved-history reader changed the explicit retry request".into(),
                        );
                    }
                    let execution_environment = native_environment(&restored, true);
                    return Ok(ClientRequest::ChatStart {
                        session: restored,
                        source: None,
                        terminate_source: false,
                        execution_environment,
                    });
                }
                if session != restored {
                    if UpgradeRecovery::candidate(&session, &restored).is_none() {
                        return Err("The daemon's upgrade replacement changed the saved conversation configuration".into());
                    }
                    *upgrade_recovery = Some((session, restored.clone()));
                }
                return Ok(ClientRequest::ChatAttach { session: restored });
            }
            Ok(_) => {
                refusal = Some(StartFailure {
                    message: "The daemon answered this chat's upgrade lineage with a different conversation.".into(),
                    recovery: super::Recovery::Blocked,
                });
            }
            Err(failure)
                if failure.recovery == super::Recovery::DaemonLost && !retry_explicit_start =>
            {
                return Err(failure);
            }
            // A daemon an installer stopped and restarted never wrote an
            // upgrade checkpoint, which is the ordinary case after an
            // application update rather than a reason to give up.
            Err(message) => refusal = Some(message),
        }
    }
    if crate::upgrade::floor::load().is_ok_and(|ledger| ledger.resume_source(&session).is_some()) {
        return Err(StartFailure::retry(
            "This conversation was stopped for the update. Its saved files are kept; the transcript preview could not be attached. Nothing was restarted.",
        ));
    }
    if existing_only {
        // Read-only restoration must not start a provider, nor turn a typed
        // permanent refusal into permission to repeat the same request.
        return Err(refusal.unwrap_or_else(|| StartFailure::retry(
            "The daemon isn't running this conversation any more, so there was nothing to rejoin, and nothing was started. Its saved conversation is kept; Reconnect continues it.",
        )));
    }
    if matches!(
        session.native_continuity,
        super::NativeContinuity::RetainedClaudeActor { .. }
    ) && session.launch.provider == crate::agent::Provider::Claude
    {
        return resume_retained_claude(
            stream,
            codec,
            attach_request,
            proof,
            session,
            resumed_from,
            refusal.map(|failure| failure.message),
            resume_origin,
            wake,
        );
    }
    if session.native_continuity.retains_provider() {
        let mut failure = refusal.unwrap_or_else(|| {
            StartFailure::retry("No authenticated native holder was available.")
        });
        failure.message = format!(
            "The saved native conversation could not be reattached. Its uncertain work was not restarted or resubmitted. {}",
            failure.message
        );
        return Err(failure);
    }
    if session.launch.provider == crate::agent::Provider::Claude && !retry_explicit_start {
        let mut failure = refusal.unwrap_or_else(|| {
            StartFailure::retry("No authenticated history attachment was available.")
        });
        failure.message = format!(
            "Saved Claude history could not be opened without starting a provider. Its exact conversation and draft are retained. {}",
            failure.message
        );
        return Err(failure);
    }
    if session.launch.session_id.is_none() {
        return Err(StartFailure::fresh(format!(
            "The daemon that was hosting this conversation is no longer running, and this card never recorded a conversation to resume. {}",
            refusal
                .map(|failure| failure.message)
                .unwrap_or_else(|| "No saved daemon proof was available either.".to_owned())
        )));
    }
    // The live daemon proved its identity during the handshake, so the start
    // carries that proof rather than the one this card saved before the
    // restart; the daemon validates it whenever it still holds a closed record
    // under this chat's id.
    session.proof = Some(proof.clone());
    let execution_environment = native_environment(&session, true);
    Ok(ClientRequest::ChatStart {
        session,
        source: None,
        terminate_source: false,
        execution_environment,
    })
}
fn startup_request(
    stream: &mut UnixStream,
    codec: &mut FrameCodec,
    next: &mut u64,
    proof: &HostSessionProof,
    request: ClientRequest,
) -> Result<ServerResponse, StartFailure> {
    let request_id = *next;
    *next += 1;
    codec
        .write(
            stream,
            &ClientEnvelope {
                version: PROTOCOL_VERSION,
                request_id,
                proof: Some(proof.clone()),
                request,
            },
        )
        .map_err(|error| StartFailure::retry(error.to_string()))?;
    receive_start(stream, codec, request_id, Some(proof))
}

/// A linked daemon can speak this wire version without enforcing a saved
/// Antigravity policy. Check the connection that will actually start the
/// provider, keeping the saved recipe and any confirmed mode intact.
fn require_antigravity_resume_policy(
    stream: &mut UnixStream,
    codec: &mut FrameCodec,
    next: &mut u64,
    proof: &HostSessionProof,
    request: &ClientRequest,
) -> Result<(), StartFailure> {
    use crate::{
        agent::Provider,
        device_service::{Operation, Reply},
    };

    let (session, from_terminal) = match request {
        ClientRequest::ChatStart {
            session, source, ..
        } => (session, source.is_some()),
        ClientRequest::ChatStartInPane { session, .. } => (session, false),
        _ => return Ok(()),
    };
    if session.launch.provider != Provider::Antigravity {
        return Ok(());
    }
    // A terminal handoff replaces the client's recipe with the live worker's.
    // The old adapter rejects the review marker before a source-free start. A
    // bare --mode leaves tool approval at the account policy, and a saved
    // bypass recipe can have a newer, narrower permission record.
    if !from_terminal
        && (session.launch.session_id.is_none()
            || crate::agent::antigravity::terminal_permission_override(
                &session.launch.recipe.arguments,
            )
            .is_some())
    {
        return Ok(());
    }
    let response = startup_request(
        stream,
        codec,
        next,
        proof,
        ClientRequest::DeviceOperation {
            operation: Operation::AccountsRead,
        },
    )?;
    if let ServerResponse::DeviceOperation {
        reply: Reply::Accounts(accounts),
    } = response
        && accounts["supports_antigravity_resume_policy"].as_bool() == Some(true)
    {
        return Ok(());
    }
    Err(StartFailure::retry(
        "This device cannot preserve the Antigravity permission mode. Update cagents on the device and try again.",
    ))
}

fn read_queue_before_direct_restart(
    stream: &mut UnixStream,
    codec: &mut FrameCodec,
    next: &mut u64,
    proof: &HostSessionProof,
    session: &Session,
    wake: &dyn Fn(Wake),
) -> Result<(), StartFailure> {
    let expected = session.id;
    let mut request = |request| startup_request(stream, codec, next, proof, request);
    let first = match request(ClientRequest::ChatReadExitedQueue {
        source: session.clone(),
        execution: None,
    })? {
        ServerResponse::ChatExitedQueue { source, queued } if source == expected => queued,
        _ => return Err("The daemon did not answer the exact ended chat's queue".into()),
    };
    if let Some(first) = first {
        let queue = ipc::collect_exited_queue(expected, first, &mut request, || {
            StartFailure::retry("The daemon returned an invalid retired input queue")
        })?;
        wake(Wake::ExitedQueue(expected, queue.messages));
    }
    Ok(())
}

fn resume_direct(
    stream: &mut UnixStream,
    codec: &mut FrameCodec,
    next: &mut u64,
    proof: &HostSessionProof,
    source: &Session,
    wake: &dyn Fn(Wake),
) -> Result<ClientRequest, StartFailure> {
    if source.proof.as_ref() != Some(proof) {
        return Err(StartFailure::retry(
            "The daemon changed after stopping the conversation. Reopen it from Resume.",
        ));
    }
    read_queue_before_direct_restart(stream, codec, next, proof, source, wake)?;
    Ok(ClientRequest::ChatResumeDirect {
        source: source.clone(),
        execution_environment: native_environment(source, true),
    })
}

fn matches_direct_resume(source: &Session, attached: &Session, snapshot: &Snapshot) -> bool {
    source.id == attached.id
        && source.proof == attached.proof
        && (source.launch == attached.launch
            || (source.launch.provider.speaks_acp()
                && source.launch.session_id.is_none()
                && super::is_confirmed_identity_update(source, attached)))
        && source.terminal == attached.terminal
        && source.owned_codex_listener == attached.owned_codex_listener
        && attached.has_valid_native_continuity()
        && snapshot.session_id == attached.launch.session_id
}

fn prepare_resume_request(
    source: Session,
    origin: Option<&ipc::PaneResumeOrigin>,
    with_queue: bool,
) -> ClientRequest {
    match origin {
        Some(origin) => ClientRequest::ChatPreparePaneResume {
            origin: Box::new(origin.clone()),
            source,
            with_queue,
        },
        None if with_queue => ClientRequest::ChatPrepareResumeWithQueue { source },
        None => ClientRequest::ChatPrepareResume { source },
    }
}

/// A retained Claude card whose helper no daemon hosts any more, typically
/// because an application update or crash outlived it.
///
/// Its conversation is still on disk, so the card asks the daemon for a
/// successor only after the old owner's exit is proved. The new allocation
/// never reuses the predecessor's census or resubmits its work. When the card
/// never learned its conversation ID, the daemon uses the confirmed history
/// or starts a conversation in place if the actor confirmed none.
fn resume_retained_claude(
    stream: &mut UnixStream,
    codec: &mut FrameCodec,
    attach_request: &mut u64,
    proof: &HostSessionProof,
    session: Session,
    resumed_from: &mut Option<Session>,
    refusal: Option<String>,
    origin: Option<&ipc::PaneResumeOrigin>,
    wake: &dyn Fn(Wake),
) -> Result<ClientRequest, StartFailure> {
    // An unnamed card also goes to the daemon: only its retirement evidence
    // proves which conversation, if any, the ended actor confirmed. Claude can
    // write a transcript before it reports the conversation ID, so the card
    // never infers a draft from the missing ID itself.
    let mut request = |request| startup_request(stream, codec, attach_request, proof, request);
    let prepared = match request(prepare_resume_request(session.clone(), origin, true)) {
        Ok(ServerResponse::ChatResumePreparedWithQueue {
            source,
            queued,
            prepared,
        }) if source == session.id => {
            if let Some(first) = queued {
                let queued = ipc::collect_exited_queue(source, first, &mut request, || {
                    StartFailure::retry("The daemon returned an invalid retired input queue")
                })?;
                wake(Wake::ExitedQueue(source, queued.messages));
            }
            prepared.map_err(start_failure)
        }
        Ok(_) => return Err("The daemon did not answer the saved conversation's resume".into()),
        Err(failure) => Err(failure),
    };
    let prepared = match prepared {
        Ok(prepared) => prepared,
        Err(mut failure) => {
            // "Yet" only where a later attempt can succeed.
            failure.message = format!(
                "The saved conversation could not be reopened{}, so nothing was restarted or resent. {}",
                if failure.recovery == super::Recovery::Blocked {
                    ""
                } else {
                    " yet"
                },
                failure.message
            );
            return Err(failure);
        }
    };
    if prepared == session {
        // The daemon still sees an owner for this allocation. It is restored,
        // never replaced, so the card waits for that owner rather than racing
        // it. When no daemon can take that owner over, closing the pane is
        // the way out: it stops the helper and keeps the saved conversation.
        return Err(StartFailure::retry(format!(
            "An earlier process still holds this conversation, so nothing was started in its place. {} If retrying does not reconnect it, close this pane to end that process; the conversation stays saved and reopens from Resume.",
            refusal.unwrap_or_else(|| "Retry once it has finished closing.".to_owned())
        )));
    }
    if !super::is_retained_resume_successor(&session, &prepared) {
        return Err("The daemon's resume changed the saved conversation".into());
    }
    *resumed_from = Some(session);
    let execution_environment = native_environment(&prepared, true);
    Ok(ClientRequest::ChatStart {
        session: prepared,
        source: None,
        terminate_source: false,
        execution_environment,
    })
}

enum PaneConnection {
    FirstSend(ipc::PaneChatStart),
    Resume(ipc::PaneResumeOrigin),
}

enum AttachmentTarget {
    Upgrade(Box<Session>),
    Exact,
}

impl ClientHandle {
    /// A handle whose snapshot the UI can render without a daemon.
    ///
    /// The peer sockets are kept open for the process lifetime so dropping the
    /// handle does not look like a protocol failure to a test that only draws.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn fixture(session: Session, snapshot: Snapshot) -> Self {
        let retirement = ClientRetirement::shared().expect("start fixture client retirement");
        let body_requested = Arc::new(AtomicBool::new(true));
        let user_item_seen = snapshot
            .items
            .iter()
            .any(|item| item.role == super::Role::User);
        let schedule = ScheduleObservation::new(snapshot.generation, snapshot.schedule.outline());
        let (stream, peer) = UnixStream::pair().expect("socket pair");
        let (cancel, cancel_peer) = UnixStream::pair().expect("socket pair");
        let (visibility_tx, visibility_rx) = crossbeam_channel::bounded(1);
        std::mem::forget(peer);
        std::mem::forget(cancel_peer);
        std::mem::forget(visibility_rx);
        let proof = HostSessionProof {
            host_session_id: crate::model::HostSessionId::new("fixture-host"),
            boot_id: crate::model::BootId::new("fixture-boot"),
            host_incarnation: crate::model::HostIncarnation::new("fixture-incarnation"),
        };
        Self {
            inner: Arc::new(Inner::new(
                InnerPayload {
                    id: session.id,
                    session,
                    upgrade_recovery: None,
                    resumed_from: None,
                    proof,
                    wire: Arc::new(Mutex::new(Wire {
                        stream,
                        codec: FrameCodec::new(ipc::MAX_FRAME_BYTES),
                        body_requested: body_requested.clone(),
                        announced: false,
                        hidings: 0,
                    })),
                    cancel,
                    publication: Arc::new(Publications::new(snapshot)),
                    body_requested,
                    user_item_seen: Arc::new(AtomicBool::new(user_item_seen)),
                    prompt_accepted: Arc::new(AtomicBool::new(false)),
                    activity: Arc::new(Mutex::new(ActivityObservation {
                        generation: 0,
                        state: ActivityState::Idle,
                        pending: false,
                    })),
                    observed: Arc::new(Mutex::new(OutputObservation::default())),
                    account_usage: Arc::default(),
                    limit: Arc::default(),
                    agent_addresses: Arc::default(),
                    schedule: Arc::new(Mutex::new(schedule)),
                    next: Arc::new(AtomicU64::new(1)),
                    alive: Arc::new(AtomicBool::new(true)),
                    visible: Arc::new(AtomicBool::new(true)),
                    wake: Arc::new(|_| {}),
                    reader: Mutex::new(None),
                    pending: Arc::new(Mutex::new(BTreeMap::new())),
                    file_pending: Arc::new(Mutex::new(BTreeMap::new())),
                    text_copy_pending: Arc::new(Mutex::new(BTreeMap::new())),
                    text_copies: AtomicUsize::new(0),
                    visibility_tx,
                    visibility_worker: Mutex::new(None),
                    presence: Arc::default(),
                    retirement_complete: None,
                },
                retirement,
            )),
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn fixture_upgrade(source: Session, session: Session, snapshot: Snapshot) -> Self {
        assert!(super::is_upgrade_recovery(&source, &session));
        assert_eq!(snapshot.session_id, session.launch.session_id);
        let proof = session.proof.clone().unwrap();
        let mut handle = Self::fixture(session.clone(), snapshot);
        let inner = Arc::get_mut(&mut handle.inner).unwrap();
        inner.proof = proof;
        inner.upgrade_recovery = Some(UpgradeRecovery {
            sessions: (source, session),
            kind: UpgradeRecoveryKind::Exact,
        });
        handle
    }

    /// A started resume successor of the stranded retained card `source`.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn fixture_resumed(source: Session, session: Session, snapshot: Snapshot) -> Self {
        assert!(super::is_retained_resume_commit(&source, &session));
        let proof = session.proof.clone().unwrap();
        let mut handle = Self::fixture(session, snapshot);
        let inner = Arc::get_mut(&mut handle.inner).unwrap();
        inner.proof = proof;
        inner.resumed_from = Some(source);
        handle
    }

    /// Drives the production connect/lineage/attach path for UI writer tests.
    /// The scripted peer closes its socket after the handshake.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn fixture_upgrade_handshake(
        source: Session,
        session: Session,
        snapshot: Snapshot,
    ) -> Result<Self, StartFailure> {
        Self::upgrade_handshake_fixture(source, session, snapshot, false)
    }

    /// [`Self::fixture_upgrade_handshake`], but the peer keeps the attachment
    /// open as a live daemon does.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn fixture_live_upgrade_handshake(
        source: Session,
        session: Session,
        snapshot: Snapshot,
    ) -> Result<Self, StartFailure> {
        Self::upgrade_handshake_fixture(source, session, snapshot, true)
    }

    #[cfg(any(test, feature = "test-support"))]
    fn upgrade_handshake_fixture(
        source: Session,
        session: Session,
        snapshot: Snapshot,
        stay_open: bool,
    ) -> Result<Self, StartFailure> {
        fixture::restore_with_lineage_on(source, Some(session), stay_open, move |request| {
            let ClientRequest::ChatAttach { session } = request else {
                panic!("expected exact upgrade attach");
            };
            ServerMessage::Response {
                response: ServerResponse::ChatAttached { session, snapshot },
            }
        })
    }

    /// Test-only access to the real start handshake and reader on a private
    /// socket. It never discovers a daemon or launches a provider.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn fixture_start_on(
        stream: UnixStream,
        session: Session,
        wake: impl Fn(Wake) + Send + Sync + 'static,
    ) -> Result<Self, StartFailure> {
        Self::connect_on(
            crate::device::registry().primary(),
            stream,
            session,
            Intent::Start,
            None,
            false,
            None,
            None,
            None,
            wake,
        )
    }

    /// Publishes `snapshot` as the reader thread would on a presentation
    /// frame, so a test can stream a transcript into a surface.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn publish_snapshot_for_test(&self, snapshot: Snapshot) {
        self.install_snapshot_for_test(snapshot);
    }

    /// Apply a fixture publication through the production delta validator and
    /// append-lineage recorder. A full-snapshot fixture intentionally resets
    /// that lineage and cannot stand in for a streaming delta benchmark.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn publish_presentation_for_test(&self, update: super::presentation::Presentation) {
        let (base, revision) = self.inner.publication.capture();
        let mut lineage = base.lineage.clone();
        let candidates = append::Lineage::candidates(&update, &base.snapshot);
        let next = update
            .apply(&base.snapshot)
            .expect("fixture publication obeys production fences");
        lineage.record(candidates, &base.snapshot, &next);
        let full = Publication::next(&base, next, true, lineage);
        let metadata = full.hidden.as_ref().unwrap().clone();
        self.inner.publication.publish(
            &base,
            revision,
            &self.inner.body_requested,
            Some(full),
            metadata,
            false,
        );
    }

    /// Build normal daemon-style deltas while retaining the production
    /// transaction validator and weak append authority. Full reset fixtures
    /// deliberately keep using publish_snapshot_for_test instead.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn publish_delta_snapshot_for_test(&self, mut next: Snapshot) {
        use super::presentation::{ChildUpdate, ItemChange, Presentation};
        let previous = self.snapshot();
        let changes = |old: &[Arc<super::Item>], items: &[Arc<super::Item>]| {
            let old: std::collections::HashMap<_, _> = old
                .iter()
                .map(|item| (item.id.as_str(), item.as_ref()))
                .collect();
            items
                .iter()
                .filter_map(|item| {
                    let before = old.get(item.id.as_str()).copied();
                    (before != Some(item.as_ref())).then(|| ItemChange::between(before, item))
                })
                .collect()
        };
        let order = next.items.iter().map(|item| item.id.clone()).collect();
        let parent = changes(&previous.items, &next.items);
        next.items.clear();
        let children = next
            .subagents
            .iter_mut()
            .map(|child| {
                let old = previous
                    .subagents
                    .iter()
                    .find(|old| old.id == child.id)
                    .map_or(&[][..], |old| old.items.as_slice());
                let update = ChildUpdate {
                    id: child.id.clone(),
                    order: child.items.iter().map(|item| item.id.clone()).collect(),
                    changes: changes(old, &child.items),
                };
                child.items.clear();
                update
            })
            .collect();
        self.publish_presentation_for_test(Presentation {
            base_generation: previous.generation,
            file_changes_unchanged: false,
            metadata: next,
            order,
            changes: parent,
            children,
        });
    }

    /// Queues a report as the reader thread would on its arrival, and says
    /// whether it would have woken the surface.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn push_account_usage_for_test(&self, report: LiveReport, observed_at: u64) -> bool {
        self.inner
            .account_usage
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(report, observed_at)
    }

    /// Records the subagent addresses the daemon sent as the reader thread
    /// would on their arrival.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn learn_agent_addresses_for_test(&self, addresses: Vec<super::AgentAddress>) {
        learn_addresses(
            &mut self
                .inner
                .agent_addresses
                .lock()
                .unwrap_or_else(|p| p.into_inner()),
            addresses,
        );
    }

    /// Records a schedule the daemon sent as the reader thread would on its
    /// arrival, returning whether it woke the window.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn observe_schedule_for_test(&self, generation: u64, schedule: super::Schedule) -> bool {
        self.inner
            .schedule
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .observe(generation, schedule)
    }

    /// Records the daemon's judgement of a usage limit as the reader thread
    /// would on its arrival.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn judge_limit_for_test(
        &self,
        limit: Option<crate::agent_execution::directory::UsageLimit>,
    ) {
        *self.inner.limit.lock().unwrap_or_else(|p| p.into_inner()) = limit;
    }

    /// Records an activity edge as the reader thread would, and says whether
    /// it would have woken the surface.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn observe_activity_for_test(&self, state: ActivityState) -> bool {
        let mut activity = self
            .inner
            .activity
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let generation = activity.generation;
        activity.observe(generation, state)
    }

    /// Whether the handle has asked its daemon to keep the snapshot current.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn is_visible_for_test(&self) -> bool {
        self.inner.visible.load(Ordering::Acquire)
    }

    /// Marks the connection lost, as the reader thread does when its daemon
    /// goes away.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn disconnect_for_test(&self) {
        self.inner.alive.store(false, Ordering::Release);
    }

    /// Deliver a full snapshot the way the reader thread takes a daemon's
    /// `ChatSnapshot` reply, sharing unchanged items with a kept body.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn deliver_snapshot_for_test(&self, snapshot: Snapshot) {
        self.inner
            .publication
            .replace(snapshot, &self.inner.body_requested, false, false);
    }

    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn replace_snapshot_for_test(&self, snapshot: Snapshot) {
        self.install_snapshot_for_test(snapshot);
    }

    /// Observe disposal of this exact publication, independently of the UI's
    /// presentation reclaimer. The signal follows destruction of its payload.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn observe_snapshot_retirement_for_test(
        &self,
    ) -> std::sync::mpsc::Receiver<std::thread::ThreadId> {
        let (completed, observed) = std::sync::mpsc::channel();
        let publication = self.inner.publication.current.load();
        assert!(
            publication.resident,
            "observe a resident transcript publication"
        );
        assert!(
            publication
                .retirement_complete
                .lock()
                .unwrap()
                .replace(completed)
                .is_none()
        );
        observed
    }

    /// Read-only metadata lookup. Does not subscribe, resume, or write a turn.
    pub fn preview(
        session: Session,
        source: HostSessionProof,
    ) -> Result<super::BindingPreview, String> {
        let socket = ipc::daemon_socket_path().map_err(|error| error.to_string())?;
        let mut stream = connect_daemon(&socket).map_err(|error| error.to_string())?;
        let mut codec = FrameCodec::new(ipc::MAX_FRAME_BYTES);
        connect_handshake(&mut stream, &mut codec, Some(&source), CHAT_LOOKUP_TIMEOUT)
            .map_err(HandshakeError::into_message)?;
        codec
            .write(
                &mut DeadlineWriter::new(&mut stream, Instant::now() + CHAT_IO_TIMEOUT),
                &ClientEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: 2,
                    proof: Some(source.clone()),
                    request: ClientRequest::ChatPreview {
                        session,
                        source: source.clone(),
                    },
                },
            )
            .map_err(|error| error.to_string())?;
        match receive(
            &mut stream,
            &mut codec,
            2,
            Some(&source),
            CHAT_LOOKUP_TIMEOUT,
        )? {
            ServerResponse::ChatPreviewed { preview } => Ok(preview),
            _ => Err("The daemon did not return a verified conversation preview".into()),
        }
    }

    /// Read-only listing of the source account's open conversations. It returns
    /// no token, so a listed row still has to be previewed before it attaches.
    pub fn candidates(
        session: Session,
        source: HostSessionProof,
    ) -> Result<Vec<super::BindingCandidate>, String> {
        let socket = ipc::daemon_socket_path().map_err(|error| error.to_string())?;
        let mut stream = connect_daemon(&socket).map_err(|error| error.to_string())?;
        let mut codec = FrameCodec::new(ipc::MAX_FRAME_BYTES);
        connect_handshake(&mut stream, &mut codec, Some(&source), CHAT_LOOKUP_TIMEOUT)
            .map_err(HandshakeError::into_message)?;
        codec
            .write(
                &mut DeadlineWriter::new(&mut stream, Instant::now() + CHAT_IO_TIMEOUT),
                &ClientEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: 2,
                    proof: Some(source.clone()),
                    request: ClientRequest::ChatCandidates {
                        session,
                        source: source.clone(),
                    },
                },
            )
            .map_err(|error| error.to_string())?;
        match receive(
            &mut stream,
            &mut codec,
            2,
            Some(&source),
            CHAT_LOOKUP_TIMEOUT,
        )? {
            ServerResponse::ChatCandidates { candidates } => Ok(candidates),
            _ => Err("The daemon did not return a verified conversation list".into()),
        }
    }

    pub fn connect(
        endpoint: DeviceEndpoint,
        session: Session,
        intent: Intent,
        source: Option<HostSessionProof>,
        terminate_source: bool,
        selection: Option<String>,
        wake: impl Fn(Wake) + Send + Sync + 'static,
    ) -> Result<Self, StartFailure> {
        // A restore runs right after an application update has stopped the
        // daemon it is about to ask for, so it starts one for the same reason a
        // new conversation does instead of failing on an absent socket.
        Self::connect_on(
            endpoint,
            chat_stream(endpoint, intent)?,
            session,
            intent,
            source,
            terminate_source,
            selection,
            None,
            None,
            wake,
        )
    }

    pub fn connect_in_pane(
        endpoint: DeviceEndpoint,
        pane: ipc::PaneChatStart,
        session: Session,
        wake: impl Fn(Wake) + Send + Sync + 'static,
    ) -> Result<Self, StartFailure> {
        let ready = crate::terminal::connect_ready_daemon_at(
            endpoint,
            crate::notifications::Application::Cagents,
        )
        .map_err(|error| error.to_string())?;
        Self::connect_on_with_pane(
            endpoint,
            ready,
            session,
            Intent::Start,
            None,
            false,
            None,
            None,
            None,
            Some(PaneConnection::FirstSend(pane)),
            wake,
        )
    }

    /// Attaches the published descriptor through its exact daemon incarnation.
    /// A different incarnation cannot resolve or restart this conversation.
    pub fn connect_exact_existing(
        endpoint: DeviceEndpoint,
        session: Session,
        wake: impl Fn(Wake) + Send + Sync + 'static,
    ) -> Result<Self, StartFailure> {
        Self::connect_on(
            endpoint,
            chat_stream(endpoint, Intent::RestoreExisting)?,
            session,
            Intent::RestoreExisting,
            None,
            false,
            None,
            None,
            Some(AttachmentTarget::Exact),
            wake,
        )
    }

    pub fn resume_in_pane(
        endpoint: DeviceEndpoint,
        origin: ipc::PaneResumeOrigin,
        session: Session,
        intent: Intent,
        wake: impl Fn(Wake) + Send + Sync + 'static,
    ) -> Result<Self, StartFailure> {
        Self::connect_on_with_pane(
            endpoint,
            chat_stream(endpoint, intent)?,
            session,
            intent,
            None,
            false,
            None,
            None,
            None,
            Some(PaneConnection::Resume(origin)),
            wake,
        )
    }

    /// Attach only the exact canonical replacement authenticated from this
    /// saved source. Unlike ordinary restore, this never starts a provider.
    pub fn connect_upgrade(
        endpoint: DeviceEndpoint,
        source: Session,
        expected: Session,
        wake: impl Fn(Wake) + Send + Sync + 'static,
    ) -> Result<Self, StartFailure> {
        Self::connect_upgrade_with_intent(endpoint, source, expected, Intent::Restore, wake)
    }

    pub fn connect_upgrade_with_intent(
        endpoint: DeviceEndpoint,
        source: Session,
        expected: Session,
        intent: Intent,
        wake: impl Fn(Wake) + Send + Sync + 'static,
    ) -> Result<Self, StartFailure> {
        if !matches!(intent, Intent::Restore | Intent::RestoreExisting) {
            return Err("Canonical recovery must attach an existing conversation".into());
        }
        if UpgradeRecovery::candidate(&source, &expected).is_none() {
            return Err("The canonical chat is not an exact upgrade of the saved source".into());
        }
        Self::connect_on(
            endpoint,
            chat_stream(endpoint, intent)?,
            source,
            intent,
            None,
            false,
            None,
            None,
            Some(AttachmentTarget::Upgrade(Box::new(expected))),
            wake,
        )
    }

    pub fn recover_account(
        endpoint: DeviceEndpoint,
        source: Session,
        replacement: Session,
        wake: impl Fn(Wake) + Send + Sync + 'static,
    ) -> Result<Self, StartFailure> {
        if !super::is_account_recovery(&source, &replacement) {
            return Err("Account recovery changed the saved conversation".into());
        }
        Self::connect_on(
            endpoint,
            chat_stream(endpoint, Intent::Start)?,
            replacement,
            Intent::Start,
            None,
            false,
            None,
            Some((source, None)),
            None,
            wake,
        )
    }

    /// Moves the idle conversation `source` to `replacement`'s account
    /// before a send, unless `cancel` takes the send back first.
    pub fn switch_account(
        endpoint: DeviceEndpoint,
        source: Session,
        replacement: Session,
        generation: u64,
        cancel: SwitchCancel,
        wake: impl Fn(Wake) + Send + Sync + 'static,
    ) -> Result<Self, StartFailure> {
        if !super::is_account_recovery(&source, &replacement) {
            return Err(StartFailure {
                message: "Account switch changed the saved conversation".into(),
                recovery: super::Recovery::NotAdmitted,
            });
        }
        if cancel.cancelled() {
            return Err(switch_withdrawn());
        }
        let ready = crate::terminal::connect_ready_daemon_for_explicit_action_at(endpoint)
            .map_err(switch_unadmitted)?;
        // Reaching a busy daemon can take a while.
        if cancel.cancelled() {
            return Err(switch_withdrawn());
        }
        Self::connect_on(
            endpoint,
            ready,
            replacement,
            Intent::Start,
            None,
            false,
            None,
            Some((source, Some((generation, cancel)))),
            None,
            wake,
        )
    }

    /// Exercise the real restore handshake against an in-process daemon in
    /// host tests, without discovering or launching any external daemon.
    #[cfg(all(any(test, feature = "test-support"), feature = "host"))]
    pub fn fixture_restore(stream: UnixStream, session: Session) -> Result<Self, StartFailure> {
        Self::fixture_restore_on(stream, session, |_| {})
    }

    #[cfg(all(any(test, feature = "test-support"), feature = "host"))]
    #[doc(hidden)]
    pub fn fixture_restore_on(
        stream: UnixStream,
        session: Session,
        wake: impl Fn(Wake) + Send + Sync + 'static,
    ) -> Result<Self, StartFailure> {
        Self::connect_on(
            crate::device::registry().primary(),
            stream,
            session,
            Intent::Restore,
            None,
            false,
            None,
            None,
            None,
            wake,
        )
    }

    #[cfg(all(any(test, feature = "test-support"), feature = "host"))]
    pub fn fixture_connect(
        stream: UnixStream,
        session: Session,
        intent: Intent,
        source: Option<HostSessionProof>,
    ) -> Result<Self, StartFailure> {
        Self::connect_on(
            crate::device::registry().primary(),
            stream,
            session,
            intent,
            source,
            false,
            None,
            None,
            None,
            |_| {},
        )
    }

    fn connect_on(
        endpoint: DeviceEndpoint,
        stream: impl Into<ChatStream>,
        session: Session,
        intent: Intent,
        source: Option<HostSessionProof>,
        terminate_source: bool,
        selection: Option<String>,
        account_recovery: Option<(Session, Option<(u64, SwitchCancel)>)>,
        attachment: Option<AttachmentTarget>,
        wake: impl Fn(Wake) + Send + Sync + 'static,
    ) -> Result<Self, StartFailure> {
        Self::connect_on_with_pane(
            endpoint,
            stream,
            session,
            intent,
            source,
            terminate_source,
            selection,
            account_recovery,
            attachment,
            None,
            wake,
        )
    }

    fn connect_on_with_pane(
        endpoint: DeviceEndpoint,
        stream: impl Into<ChatStream>,
        session: Session,
        intent: Intent,
        source: Option<HostSessionProof>,
        terminate_source: bool,
        selection: Option<String>,
        account_recovery: Option<(Session, Option<(u64, SwitchCancel)>)>,
        attachment: Option<AttachmentTarget>,
        pane: Option<PaneConnection>,
        wake: impl Fn(Wake) + Send + Sync + 'static,
    ) -> Result<Self, StartFailure> {
        let (pane, resume_origin) = match pane {
            Some(PaneConnection::FirstSend(pane)) => (Some(pane), None),
            Some(PaneConnection::Resume(origin)) => (None, Some(origin)),
            None => (None, None),
        };
        let resume_origin = resume_origin.as_ref();
        // Nothing has been asked of the daemon until the request below is
        // written. A switch that fails before then moved nothing.
        let unasked = account_recovery.is_some();
        let switch_cancel = account_recovery
            .as_ref()
            .and_then(|(_, automatic)| automatic.as_ref())
            .map(|(_, cancel)| cancel.clone());
        let retirement = ClientRetirement::for_client(session.id).map_err(|message| {
            if unasked {
                StartFailure {
                    message,
                    recovery: super::Recovery::NotAdmitted,
                }
            } else {
                message.into()
            }
        })?;
        if intent == Intent::RestoreExisting
            && (source.is_some()
                || terminate_source
                || selection.is_some()
                || account_recovery.is_some())
        {
            return Err("Recovery restoration may only attach existing conversations".into());
        }
        if intent == Intent::OpenHistory
            && (source.is_some()
                || terminate_source
                || selection.is_some()
                || account_recovery.is_some()
                || attachment.is_some()
                || pane.is_some()
                || resume_origin.is_some()
                || session.terminal.is_some()
                || session.owned_codex_listener.is_some()
                || session.native_continuity.retains_provider()
                || !session.launch.reads_history_once_gone())
        {
            return Err("Read-only history must name a saved Claude conversation".into());
        }
        let parked_codex_retry =
            intent == Intent::RetryStart && is_parked_codex_retry_source(&session);
        if intent == Intent::RetryStart
            && (source.is_some()
                || terminate_source
                || selection.is_some()
                || account_recovery.is_some()
                || attachment.is_some()
                || session.terminal.is_some()
                || session.launch.session_id.is_none()
                || (session.native_continuity.retains_provider() && !parked_codex_retry))
        {
            return Err("Only an exact explicit history start can be retried".into());
        }
        let retained_resume = matches!(
            session.native_continuity,
            super::NativeContinuity::RetainedClaudeActor { .. }
        ) && session.launch.provider == crate::agent::Provider::Claude;
        let direct_acp_resume = session.launch.provider.speaks_acp() && session.terminal.is_none();
        if intent == Intent::Resume
            && (source.is_some()
                || terminate_source
                || selection.is_some()
                || account_recovery.is_some()
                || attachment.is_some()
                || (!retained_resume
                    && (!matches!(
                        session.launch.provider,
                        crate::agent::Provider::Claude
                            | crate::agent::Provider::Codex
                            | crate::agent::Provider::Antigravity
                            | crate::agent::Provider::Muse
                    ) || (!direct_acp_resume && session.launch.session_id.is_none())
                        || session.proof.is_none()
                        || (session.terminal.is_some()
                            && session.launch.provider != crate::agent::Provider::Muse))))
        {
            return Err(StartFailure::from(
                "Only an exact stopped conversation can be resumed in its card",
            ));
        }
        if let Some(AttachmentTarget::Upgrade(expected)) = &attachment
            && (!matches!(intent, Intent::Restore | Intent::RestoreExisting)
                || source.is_some()
                || terminate_source
                || selection.is_some()
                || account_recovery.is_some()
                || UpgradeRecovery::candidate(&session, expected).is_none())
        {
            return Err("The canonical chat is not an exact upgrade of the saved source".into());
        }
        let wake: Arc<dyn Fn(Wake) + Send + Sync> = Arc::new(wake);
        let mut codec = FrameCodec::new(ipc::MAX_FRAME_BYTES);
        let exact_attachment = matches!(&attachment, Some(AttachmentTarget::Exact));
        let expected = match &attachment {
            Some(AttachmentTarget::Upgrade(expected)) => expected.proof.clone(),
            Some(AttachmentTarget::Exact) => Some(
                session
                    .proof
                    .clone()
                    .filter(HostSessionProof::is_complete)
                    .ok_or("An exact chat attachment requires a complete daemon proof")?,
            ),
            None => source.clone(),
        };
        let open_history = intent == Intent::OpenHistory;
        let (mut stream, proof, can_resolve_existing) =
            chat_handshake(stream.into(), &mut codec, expected.as_ref(), intent).map_err(
                |error| {
                    if unasked {
                        switch_unasked(error)
                    } else if intent == Intent::RestoreExisting {
                        attach_unasked(endpoint, error, expected.is_some())
                    } else {
                        connect_failure(error, expected.is_some())
                    }
                },
            )?;
        let mut session = session;
        if intent == Intent::Start
            && source.is_none()
            && session.terminal.is_some()
            && session.owns_codex_listener()
        {
            // A stopped CLI has no live PTY proof. The daemon must match the
            // retained actor and exact descriptor under this authenticated epoch.
            session.proof = Some(proof.clone());
        }
        let mut id = session.id;
        let mut attach_request = 2;
        let mut upgrade_recovery = None;
        let mut resumed_from = None;
        let direct_resume = (intent == Intent::Resume && !retained_resume).then(|| session.clone());
        let exact_session = exact_attachment.then(|| session.clone());
        let expected_history = open_history.then(|| {
            let mut expected = session.clone();
            expected.proof = Some(proof.clone());
            expected
        });
        enum AttachRequest {
            Baseline(Box<ClientRequest>),
            History(ipc::named::NamedEnvelope),
        }
        impl AttachRequest {
            fn baseline(request: ClientRequest) -> Self {
                Self::Baseline(Box::new(request))
            }
        }
        let request = if open_history {
            AttachRequest::History(
                ipc::named::NamedEnvelope::new(
                    PROTOCOL_VERSION,
                    attach_request,
                    proof.clone(),
                    ipc::named::ChatOpenHistory::CAPABILITY,
                    ipc::named::ChatOpenHistory { session },
                )
                .map_err(|error| error.to_string())?,
            )
        } else if exact_attachment {
            AttachRequest::baseline(ClientRequest::ChatAttach { session })
        } else if let Some(AttachmentTarget::Upgrade(expected)) = attachment {
            if expected.proof.as_ref() != Some(&proof) {
                return Err("The canonical chat belongs to a different daemon".into());
            }
            let request_id = attach_request;
            attach_request += 1;
            let existing_only = intent == Intent::RestoreExisting;
            send_upgrade_chat(
                &mut stream,
                &mut codec,
                request_id,
                &proof,
                session.clone(),
                existing_only,
                can_resolve_existing,
            )?;
            match receive_upgrade_chat(&mut stream, &mut codec, request_id, &proof, existing_only)?
            {
                ServerResponse::UpgradeChatResolved { session: resolved }
                    if resolved == *expected => {}
                _ => {
                    return Err("The daemon did not authenticate the exact canonical chat".into());
                }
            }
            let expected = *expected;
            upgrade_recovery = Some((session, expected.clone()));
            AttachRequest::baseline(ClientRequest::ChatAttach { session: expected })
        } else if let Some((source, automatic)) = account_recovery {
            let execution_environment = native_environment(&session, true);
            AttachRequest::baseline(ClientRequest::ChatRecoverAccount {
                source,
                replacement: session,
                idle_generation: automatic.map(|(generation, _)| generation),
                execution_environment,
            })
        } else if let Some(token) = selection {
            if intent != Intent::Start || terminate_source {
                return Err("Selected conversation activation requires a non-destructive shared-server attachment".into());
            }
            AttachRequest::baseline(ClientRequest::ChatStartSelected {
                session,
                source: source
                    .ok_or("Selected conversation activation requires a proven source terminal")?,
                token,
            })
        } else if let Some(source) = &direct_resume {
            AttachRequest::baseline(resume_direct(
                &mut stream,
                &mut codec,
                &mut attach_request,
                &proof,
                source,
                wake.as_ref(),
            )?)
        } else if intent == Intent::Resume {
            // Only this daemon's own proof names the ended actor it still
            // holds. A card from an earlier incarnation has no actor here to
            // retire, and its ordinary restore already resumes it from disk.
            AttachRequest::baseline(if session.proof.as_ref() != Some(&proof) {
                restore(
                    &mut stream,
                    &mut codec,
                    &mut attach_request,
                    &proof,
                    session,
                    &mut upgrade_recovery,
                    &mut resumed_from,
                    Intent::Restore,
                    can_resolve_existing,
                    resume_origin,
                    wake.as_ref(),
                )?
            } else {
                resume_retained_claude(
                    &mut stream,
                    &mut codec,
                    &mut attach_request,
                    &proof,
                    session,
                    &mut resumed_from,
                    None,
                    resume_origin,
                    wake.as_ref(),
                )?
            })
        } else if intent == Intent::Start
            && crate::upgrade::floor::load()
                .is_ok_and(|ledger| ledger.resume_source(&session).is_some())
        {
            // A history projection can match several stopped sources. Only
            // the daemon can verify the exact origin of its mounted reader.
            let request_id = attach_request;
            attach_request += 1;
            codec
                .write(
                    &mut stream,
                    &ClientEnvelope {
                        version: PROTOCOL_VERSION,
                        request_id,
                        proof: Some(proof.clone()),
                        request: prepare_resume_request(session.clone(), resume_origin, false),
                    },
                )
                .map_err(|error| error.to_string())?;
            let prepared = match receive(
                &mut stream,
                &mut codec,
                request_id,
                Some(&proof),
                CHAT_ATTACH_TIMEOUT,
            )? {
                ServerResponse::ChatResumePrepared { session: prepared }
                    if super::is_retained_resume_successor(&session, &prepared) =>
                {
                    prepared
                }
                _ => return Err(
                    "The stopped conversation did not receive its exact proof-checked successor"
                        .into(),
                ),
            };
            resumed_from = Some(session);
            let execution_environment = native_environment(&prepared, true);
            AttachRequest::baseline(ClientRequest::ChatStart {
                session: prepared,
                source: None,
                terminate_source: false,
                execution_environment,
            })
        } else if intent == Intent::Start {
            // A direct actor can be replaced at the same allocation. Read
            // its exact eligible receipt before sending the replacing Start.
            // A foreign descriptor or a new allocation cannot authorize it.
            if source.is_none()
                && session.proof.as_ref() == Some(&proof)
                && session.launch.session_id.is_some()
                && session.terminal.is_none()
                && !session.native_continuity.retains_provider()
            {
                read_queue_before_direct_restart(
                    &mut stream,
                    &mut codec,
                    &mut attach_request,
                    &proof,
                    &session,
                    wake.as_ref(),
                )?;
            }
            let execution_environment = native_environment(&session, source.is_none());
            AttachRequest::baseline(match pane {
                Some(pane) => ClientRequest::ChatStartInPane {
                    pane,
                    session,
                    execution_environment,
                },
                None => ClientRequest::ChatStart {
                    session,
                    source,
                    terminate_source,
                    execution_environment,
                },
            })
        } else {
            AttachRequest::baseline(restore(
                &mut stream,
                &mut codec,
                &mut attach_request,
                &proof,
                session,
                &mut upgrade_recovery,
                &mut resumed_from,
                intent,
                can_resolve_existing,
                resume_origin,
                wake.as_ref(),
            )?)
        };
        let baseline = match &request {
            AttachRequest::Baseline(request) => Some(request.as_ref()),
            AttachRequest::History(_) => None,
        };
        if (endpoint.is_remote() || crate::device::is_bridge_stream(&stream))
            && let Some(request) = baseline
        {
            require_antigravity_resume_policy(
                &mut stream,
                &mut codec,
                &mut attach_request,
                &proof,
                request,
            )?;
        }
        if let Some(ClientRequest::ChatStart { session, .. }) = baseline
            && resumed_from.is_some()
        {
            // A proved successor is attached under the identity the daemon
            // allocated for it, never the stranded allocation's.
            id = session.id;
        }
        let pane_retry = baseline
            .filter(|request| matches!(request, ClientRequest::ChatStartInPane { .. }))
            .cloned();
        let pane_deadline = Instant::now() + Duration::from_secs(15);
        let mut pane_wait = Duration::from_millis(50);
        // A switch cancelled by now is never asked for; one cancelled from
        // here on is withdrawn through this connection until it is answered.
        let switch_asked = switch_cancel
            .as_ref()
            .map(|cancel| cancel.ask(&stream))
            .transpose()?;
        let mut writer = DeadlineWriter::new(&mut stream, Instant::now() + CHAT_IO_TIMEOUT);
        let sent = match request {
            AttachRequest::Baseline(request) => codec.write(
                &mut writer,
                &ClientEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: attach_request,
                    proof: Some(proof.clone()),
                    request: *request,
                },
            ),
            AttachRequest::History(history) => codec.write(&mut writer, &history.wire()),
        };
        sent.map_err(|error| {
            // Cancelling closed the write side under the request, so
            // the daemon read at most part of it and did nothing.
            if switch_cancel.as_ref().is_some_and(SwitchCancel::cancelled) {
                switch_withdrawn()
            } else {
                error.to_string().into()
            }
        })?;
        // Activity can race the attach response after subscription is installed.
        // Keep only the newest scalar state; the snapshot generation fences any
        // edge older than the handshake snapshot.
        let mut early_activity = None;
        let mut early_observed = OutputObservation::default();
        let mut early_usage = AccountUsage::default();
        let mut early_limit = None;
        let mut early_addresses = AgentAddresses::default();
        let mut early_model = None;
        let mut early_schedule = None;
        let mut ended_queues = VecDeque::new();
        let mut seen_queue_executions = [None; 2];
        let mut attach_deadline = Instant::now() + CHAT_ATTACH_TIMEOUT;
        let (session, mut initial) = loop {
            #[cfg(feature = "ui")]
            let health_request = crate::daemon_health::begin();
            let mut reader = DeadlineReader::new(&mut stream, attach_deadline);
            let frame = if open_history {
                codec.read_decoding(&mut reader, |payload| {
                    read_history_attachment(payload, attach_request)
                })
            } else {
                codec.read(&mut reader)
            };
            #[cfg(feature = "ui")]
            match &frame {
                Err(error) => crate::daemon_health::frame_with_budget(
                    &stream,
                    Some(error),
                    health_request,
                    Some(CHAT_ATTACH_TIMEOUT),
                ),
                Ok(None) => crate::daemon_health::disconnected(&stream, health_request),
                _ => {}
            }
            let envelope: ServerEnvelope = frame
                .map_err(|error| frame_read_error(error, CHAT_ATTACH_TIMEOUT))?
                .ok_or("Daemon disconnected")?;
            if envelope.version != PROTOCOL_VERSION {
                #[cfg(feature = "ui")]
                crate::daemon_health::incompatible_stream(
                    &stream,
                    envelope.version,
                    health_request,
                );
                return Err("Daemon version mismatch; use matched cagents executables".into());
            }
            if envelope.proof != proof {
                return Err("Daemon identity changed during native chat attachment".into());
            }
            match envelope.message {
                ServerMessage::ChatQueueEnded {
                    source,
                    execution,
                    current,
                } if source.id == id && envelope.request_id.is_none() => {
                    if remember_queue_execution(&mut seen_queue_executions, execution)? {
                        ended_queues.push_back(CompletedQueueNotice {
                            source,
                            execution: Some(execution),
                            current,
                        });
                    }
                }
                ServerMessage::ChatActivity {
                    chat_id,
                    state,
                    generation,
                } if chat_id == id && envelope.request_id.is_none() => {
                    early_activity = Some((generation, state));
                }
                ServerMessage::ChatObserved { chat_id, epoch }
                    if chat_id == id && envelope.request_id.is_none() =>
                {
                    early_observed.observe(epoch);
                }
                ServerMessage::ChatActiveModel {
                    chat_id,
                    revision,
                    model,
                } if chat_id == id && envelope.request_id.is_none() => {
                    if early_model
                        .as_ref()
                        .is_none_or(|(known, _)| *known < revision)
                    {
                        early_model = Some((revision, model));
                    }
                }
                ServerMessage::ChatAccountUsage {
                    chat_id,
                    report,
                    observed_at,
                } if chat_id == id && envelope.request_id.is_none() => {
                    early_usage.push(report, observed_at);
                }
                ServerMessage::ChatLimit { chat_id, limit }
                    if chat_id == id && envelope.request_id.is_none() =>
                {
                    early_limit = limit;
                }
                ServerMessage::ChatAgentAddresses { chat_id, addresses }
                    if chat_id == id && envelope.request_id.is_none() =>
                {
                    learn_addresses(&mut early_addresses, addresses);
                }
                ServerMessage::ChatSchedule {
                    chat_id,
                    generation,
                    schedule,
                } if chat_id == id && envelope.request_id.is_none() => {
                    if early_schedule
                        .as_ref()
                        .is_none_or(|(known, _)| *known <= generation)
                    {
                        early_schedule = Some((generation, schedule));
                    }
                }
                ServerMessage::Response {
                    response: ServerResponse::ChatAttached { session, snapshot },
                } if session.id == id && envelope.request_id == Some(attach_request) => {
                    #[cfg(feature = "ui")]
                    crate::daemon_health::frame(&stream, None, health_request);
                    break (session, snapshot);
                }
                ServerMessage::Error(error) if envelope.request_id == Some(attach_request) => {
                    #[cfg(feature = "ui")]
                    crate::daemon_health::frame(&stream, None, health_request);
                    if error.code == ipc::ProtocolErrorCode::QueueFull
                        && error.retryable
                        && Instant::now() < pane_deadline
                        && let Some(request) = &pane_retry
                    {
                        // The model publisher may still be registering the pane.
                        // This correlated refusal started nothing; retry this exact
                        // candidate off the UI thread, never a fresh identity.
                        thread::sleep(pane_wait);
                        pane_wait = (pane_wait * 2).min(Duration::from_millis(200));
                        codec
                            .write(
                                &mut DeadlineWriter::new(
                                    &mut stream,
                                    Instant::now() + CHAT_IO_TIMEOUT,
                                ),
                                &ClientEnvelope {
                                    version: PROTOCOL_VERSION,
                                    request_id: attach_request,
                                    proof: Some(proof.clone()),
                                    request: request.clone(),
                                },
                            )
                            .map_err(|error| error.to_string())?;
                        attach_deadline = Instant::now() + CHAT_ATTACH_TIMEOUT;
                        continue;
                    }
                    let mut failure = start_failure(error);
                    if intent == Intent::Start && failure.recovery == super::Recovery::UpdateStopped
                    {
                        // This was already an explicit start of the saved
                        // conversation. The same action cannot recover it.
                        failure.recovery = super::Recovery::Blocked;
                    }
                    if matches!(intent, Intent::RestoreExisting | Intent::OpenHistory)
                        && !failure.recovery.is_blocked()
                    {
                        // An ordinary recovery attachment cannot enter the
                        // account-recovery path, whose callback starts a
                        // provider. Account changes remain explicit actions.
                        // A typed permanent refusal stays blocked: repeating
                        // the same attachment cannot succeed.
                        failure.recovery = super::Recovery::Retry;
                        if intent == Intent::RestoreExisting {
                            failure.message.push_str(" This recovery pane only attaches existing conversations. Restore its account in Settings if needed, then choose Start or Resume explicitly; Retry only attempts attachment.");
                        }
                    }
                    return Err(failure);
                }
                _ => return Err("Daemon did not attach the exact native chat".into()),
            }
        };
        drop(switch_asked);
        if exact_session.is_some_and(|expected| expected != session) {
            return Err("The daemon did not attach the exact published chat".into());
        }
        if expected_history.is_some_and(|expected| expected != session) {
            return Err("The daemon did not open the exact saved-history reader".into());
        }
        if let Some(source) = direct_resume
            && (!matches_direct_resume(&source, &session, &initial)
                || initial.exited
                || !initial.ready
                || initial.read_only_reason.is_some())
        {
            return Err(StartFailure::retry(
                "The original conversation did not reopen.",
            ));
        }
        if parked_codex_retry
            && (initial.exited || !initial.ready || initial.read_only_reason.is_some())
        {
            return Err(StartFailure::retry(
                "The original Codex conversation did not reopen.",
            ));
        }
        if let Some((revision, model)) = early_model {
            initial.active_model_revision = revision;
            initial.active_model = model;
        }
        if ended_queues.is_empty()
            && initial.exited
            && !initial.queued_messages.is_empty()
            && !session.closes_without_hosted_actor()
        {
            ended_queues.push_back(CompletedQueueNotice {
                source: session.clone(),
                execution: None,
                current: false,
            });
        }
        let upgrade_recovery = upgrade_recovery
            .map(|(source, resolved)| {
                UpgradeRecovery::confirmed(source, resolved, &session, &initial)
            })
            .transpose()?;
        crate::descriptor::set_read_timeout_or_hangup(&stream, None).map_err(|e| e.to_string())?;
        crate::descriptor::set_write_timeout_or_hangup(&stream, Some(CHAT_IO_TIMEOUT))
            .map_err(|e| e.to_string())?;
        let mut reader_stream = stream.try_clone().map_err(|e| e.to_string())?;
        let cancel = stream.try_clone().map_err(|error| error.to_string())?;
        let body_requested = Arc::new(AtomicBool::new(true));
        let wire = Arc::new(Mutex::new(Wire {
            stream,
            codec: FrameCodec::new(ipc::MAX_CLIENT_FRAME_BYTES),
            body_requested: body_requested.clone(),
            announced: false,
            hidings: 0,
        }));
        let mut activity = ActivityObservation {
            generation: initial.generation,
            state: initial.activity(),
            pending: false,
        };
        if let Some((generation, state)) = early_activity {
            activity.observe(generation, state);
        }
        let activity = Arc::new(Mutex::new(activity));
        let observed = Arc::new(Mutex::new(early_observed));
        let account_usage = Arc::new(Mutex::new(early_usage));
        let limit = Arc::new(Mutex::new(early_limit));
        let agent_addresses = Arc::new(Mutex::new(early_addresses));
        let mut schedule = ScheduleObservation::new(initial.generation, initial.schedule.outline());
        if let Some((generation, early)) = early_schedule {
            schedule.observe(generation, early);
        }
        let schedule = Arc::new(Mutex::new(schedule));
        // Attachment also serves non-UI callers that inspect the initial
        // publication directly. The UI immediately sets its actual visibility;
        // an unvisited hidden pane releases this body without preparing it.
        tracing::trace!(target: "cagents::memory", process_id = std::process::id(), owner = "chat_client", chat_id = %session.id, resident_bytes = initial.transcript_bytes());
        let user_item_seen = Arc::new(AtomicBool::new(
            initial
                .items
                .iter()
                .any(|item| item.role == super::Role::User),
        ));
        let prompt_accepted = Arc::new(AtomicBool::new(false));
        let publication = Arc::new(Publications::new(initial));
        let next = Arc::new(AtomicU64::new(attach_request + 1));
        let alive = Arc::new(AtomicBool::new(true));
        let visible = Arc::new(AtomicBool::new(false));
        let pending: Pending = Arc::new(Mutex::new(BTreeMap::new()));
        let file_pending: FilePending = Arc::new(Mutex::new(BTreeMap::new()));
        let text_copy_pending: TextCopyPending = Arc::new(Mutex::new(BTreeMap::new()));
        let (visibility_tx, visibility_rx) = crossbeam_channel::bounded(1);
        let presence = Arc::new(Presence::default());
        let inner = Arc::new(Inner::new(
            InnerPayload {
                id,
                session,
                upgrade_recovery,
                resumed_from,
                proof: proof.clone(),
                wire: wire.clone(),
                cancel,
                publication: publication.clone(),
                body_requested: body_requested.clone(),
                user_item_seen: user_item_seen.clone(),
                prompt_accepted: prompt_accepted.clone(),
                activity: activity.clone(),
                observed: observed.clone(),
                account_usage: account_usage.clone(),
                limit: limit.clone(),
                agent_addresses: agent_addresses.clone(),
                schedule: schedule.clone(),
                next: next.clone(),
                alive: alive.clone(),
                wake: wake.clone(),
                visible: visible.clone(),
                reader: Mutex::new(None),
                pending: pending.clone(),
                file_pending: file_pending.clone(),
                text_copy_pending: text_copy_pending.clone(),
                text_copies: AtomicUsize::new(0),
                visibility_tx,
                visibility_worker: Mutex::new(None),
                presence: presence.clone(),
                #[cfg(any(test, feature = "test-support"))]
                retirement_complete: None,
            },
            retirement,
        ));
        let visibility_wire = wire.clone();
        let visibility_alive = alive.clone();
        let visibility_value = visible.clone();
        let visibility_proof = proof.clone();
        let visibility_next = next.clone();
        let visibility_worker = thread::Builder::new()
            .name(format!("chat-visibility-{id}"))
            .spawn(move || {
                trace_worker_stack("chat_visibility");
                // The daemon starts out knowing of no follow-ups held here.
                let mut holds_followups = false;
                while visibility_rx.recv().is_ok() {
                    if !visibility_alive.load(Ordering::Acquire) {
                        break;
                    }
                    let held = presence.holds_followups.load(Ordering::Acquire);
                    let requests = [
                        (held != holds_followups)
                            .then_some(ClientRequest::ChatHoldsFollowups { chat_id: id, held }),
                        presence.visibility.swap(false, Ordering::AcqRel).then(|| {
                            ClientRequest::ChatVisibility {
                                chat_id: id,
                                visible: visibility_value.load(Ordering::Acquire),
                            }
                        }),
                    ];
                    holds_followups = held;
                    let sent = requests.into_iter().flatten().try_for_each(|request| {
                        transmit(
                            &visibility_wire,
                            &visibility_proof,
                            visibility_next.fetch_add(1, Ordering::Relaxed),
                            request,
                        )
                    });
                    if sent.is_err() {
                        let _ = visibility_wire
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .stream
                            .shutdown(Shutdown::Both);
                        break;
                    }
                }
            })
            .map_err(|error| error.to_string())?;
        *inner
            .visibility_worker
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(visibility_worker);
        let visibility_stop = inner.visibility_tx.clone();
        // Ready consumes any pre-attachment unread edge; do not publish a wake
        // before the UI has installed the matching runtime generation.
        let worker = thread::Builder::new().name(format!("chat-client-{id}")).spawn(move || {
            trace_worker_stack("chat_reader");
            publication.bind_source_thread();
            let mut read_pending = false;
            let mut sent_read = SentRead { id: 0, hidings: 0 };
            let mut read_again = false;
            let mut resync = false;
            // Since when the agent's process has been missing reads, and when
            // it last missed one.
            let mut unanswered: Option<(Instant, Instant)> = None;
            let first_queue_read = ended_queues
                .pop_front()
                .map(|notice| CompletedQueueRead::begin(&wire, &proof, &next, notice))
                .transpose();
            let failure = match first_queue_read {
                Err(error) => error,
                Ok(mut queue_read) => loop {
                let envelope: ServerEnvelope = match codec.read(&mut reader_stream) {
                    Ok(Some(value)) => value,
                    Ok(None) => break "Chat daemon disconnected; exact session retained for reattachment".into(),
                    Err(error) => break format!("Chat daemon frame failed: {error}"),
                };
                if !body_requested.load(Ordering::Acquire) { codec.release_spare(); }
                if envelope.version != PROTOCOL_VERSION || envelope.proof != proof { break "Chat daemon identity/version changed; refusing replacement".into(); }
                if queue_read.as_ref().is_some_and(|read| Some(read.request) == envelope.request_id) {
                    let read = queue_read.take().expect("checked correlated queue reply");
                    match read.accept(&wire, &proof, &next, envelope.message, wake.as_ref()) {
                        Ok(read) => queue_read = read,
                        Err(error) => break error,
                    }
                    if queue_read.is_none()
                        && let Some(notice) = ended_queues.pop_front()
                    {
                        match CompletedQueueRead::begin(&wire, &proof, &next, notice) {
                            Ok(read) => queue_read = Some(read),
                            Err(error) => break error,
                        }
                    }
                    continue;
                }
                if matches!(&envelope.message, ServerMessage::Response { response: ServerResponse::ChatClosed { .. } | ServerResponse::ChatTerminal { .. } }) {
                    let (chat_id, final_snapshot, terminal) = match envelope.message {
                        ServerMessage::Response { response: ServerResponse::ChatClosed { chat_id, snapshot } } => (chat_id, snapshot, None),
                        ServerMessage::Response { response: ServerResponse::ChatTerminal { chat_id, session, snapshot } } => (chat_id, snapshot, Some(session)),
                        _ => unreachable!(),
                    };
                    if chat_id!=id { break "Daemon closed a different chat".into(); }
                    if terminal.is_some() && !final_snapshot.exited {
                        // A shared-server CLI is another view, not a closed
                        // native actor. Keep this connection and pending work.
                        user_item_seen.fetch_or(final_snapshot.items.iter().any(|item| item.role == super::Role::User), Ordering::AcqRel);
                        let resident = publication.replace(final_snapshot, &body_requested, false, false);
                        if resident != Some(true) && body_requested.load(Ordering::Acquire) {
                            resync = true;
                            read_again = true;
                            if visible.load(Ordering::Acquire) && !read_pending {
                                match transmit_read(&wire, &proof, next.fetch_add(1, Ordering::Relaxed), ClientRequest::ChatRead { chat_id: id, after_generation: None }) {
                                    Ok(sent) => { read_pending = sent.is_some(); read_again = sent.is_none(); sent_read = sent.unwrap_or(sent_read); }
                                    Err(error) => break error,
                                }
                            }
                        }
                        if let Some(reply) = envelope.request_id.and_then(|id| pending.lock().unwrap_or_else(|p|p.into_inner()).remove(&id)) {
                            let _ = reply.reply.try_send(Ok(terminal));
                        }
                        wake(Wake::Changed);
                        continue;
                    }
                    alive.store(false, Ordering::Release);
                    user_item_seen.fetch_or(final_snapshot.items.iter().any(|item| item.role == super::Role::User), Ordering::AcqRel);
                    publication.replace(final_snapshot, &body_requested, false, true);
                    {
                        let mut activity = activity.lock().unwrap_or_else(|p| p.into_inner());
                        activity.state = ActivityState::Unknown;
                        activity.pending = false;
                    }
                    alive.store(false,Ordering::Release);
                    let _=visibility_stop.try_send(());
                    let _=reader_stream.shutdown(Shutdown::Both);
                    let replies=std::mem::take(&mut *pending.lock().unwrap_or_else(|p|p.into_inner()));
                    for (request,reply) in replies {
                        if Some(request) == envelope.request_id {
                            let _ = reply.reply.try_send(Ok(terminal.clone()));
                        } else {
                            reply.disconnected("Chat was explicitly closed");
                        }
                    }
                    for (_,reply) in std::mem::take(&mut *file_pending.lock().unwrap_or_else(|p|p.into_inner())) {let _=reply.try_send(Err("Chat was explicitly closed".into()));}
                    for (_,reply) in std::mem::take(&mut *text_copy_pending.lock().unwrap_or_else(|p|p.into_inner())) {let _=reply.try_send(Err("Chat was explicitly closed".into()));}
                    wake(Wake::Changed);
                    return;
                }
                if let Some(reply)=envelope.request_id.and_then(|request|text_copy_pending.lock().unwrap_or_else(|p|p.into_inner()).remove(&request)) {
                    let result = text_copy_response(id, envelope.message);
                    let _=reply.try_send(result);
                    continue;
                }
                if let Some(reply)=envelope.request_id.and_then(|request|file_pending.lock().unwrap_or_else(|p|p.into_inner()).remove(&request)) {
                    let result=match envelope.message {
                        ServerMessage::Response{response:ServerResponse::ChatFileChanges{chat_id,summary}} if chat_id==id=>Ok(super::FileChangeReply::Files(summary)),
                        ServerMessage::Response{response:ServerResponse::ChatFileChangePatches{chat_id,page}} if chat_id==id=>Ok(super::FileChangeReply::Patches(page)),
                        ServerMessage::Error(error)=>Err(error.message),
                        _=>Err("Unexpected file changes reply".into()),
                    };
                    let _=reply.try_send(result);
                    continue;
                }
                if let Some(reply) = envelope.request_id.and_then(|id| pending.lock().unwrap_or_else(|p| p.into_inner()).remove(&id)) {
                    // Latch the authenticated prompt receipt before either EOF
                    // or delayed UI delivery can restore its sendable draft.
                    // Other Accepted replies do not prove prompt acceptance.
                    if reply.prompt && matches!(&envelope.message, ServerMessage::Response { response: ServerResponse::Accepted }) {
                        prompt_accepted.store(true, Ordering::Release);
                    }
                    let result = match envelope.message { ServerMessage::Response { response: ServerResponse::Accepted | ServerResponse::Detached } => Ok(None), ServerMessage::Error(error) => Err(start_failure(error)), _ => Err("Unexpected chat command response".into()) };
                    let _ = reply.reply.try_send(result);
                    // Request-specific command failures are delivered to the
                    // caller; they do not make presentation unavailable.
                    continue;
                }
                match envelope.message {
                    ServerMessage::ChatQueueEnded { source, execution, current }
                        if source.id == id && envelope.request_id.is_none() =>
                    {
                        match remember_queue_execution(&mut seen_queue_executions, execution) {
                            Ok(false) => {},
                            Ok(true) => {
                                let notice = CompletedQueueNotice { source, execution: Some(execution), current };
                                if queue_read.is_none() {
                                    match CompletedQueueRead::begin(&wire, &proof, &next, notice) {
                                        Ok(read) => queue_read = Some(read),
                                        Err(error) => break error,
                                    }
                                } else {
                                    // The host stores one transfer per connection.
                                    ended_queues.push_back(notice);
                                }
                            }
                            Err(error) => break error.into(),
                        }
                    },
                    ServerMessage::ChatChanged { chat_id } if chat_id == id && visible.load(Ordering::Acquire) => {
                        if read_pending { read_again = true; continue; }
                        read_again = true;
                    },
                    ServerMessage::ChatChanged { chat_id } if chat_id == id => {},
                    ServerMessage::ChatObserved { chat_id, epoch } if chat_id == id => {
                        if !visible.load(Ordering::Acquire)
                            && observed.lock().unwrap_or_else(|p| p.into_inner()).observe(epoch)
                        {
                            wake(Wake::Observed);
                        }
                    },
                    ServerMessage::ChatActivity { chat_id, state, generation } if chat_id == id => {
                        let changed = activity.lock().unwrap_or_else(|p| p.into_inner())
                            .observe(generation, state);
                        if changed { wake(Wake::Activity); }
                    },
                    ServerMessage::ChatActiveModel { chat_id, revision, model } if chat_id == id => {
                        if publication.active_model(revision, model, &body_requested) { wake(Wake::Changed); }
                    },
                    ServerMessage::ChatAccountUsage { chat_id, report, observed_at } if chat_id == id => {
                        let first = account_usage.lock().unwrap_or_else(|p| p.into_inner())
                            .push(report, observed_at);
                        if first { wake(Wake::AccountUsage); }
                    },
                    ServerMessage::ChatLimit { chat_id, limit: judged } if chat_id == id => {
                        let changed = {
                            let mut known = limit.lock().unwrap_or_else(|p| p.into_inner());
                            let changed = *known != judged;
                            *known = judged;
                            changed
                        };
                        if changed { wake(Wake::Limit); }
                    },
                    ServerMessage::ChatAgentAddresses { chat_id, addresses } if chat_id == id => {
                        let learned = learn_addresses(
                            &mut agent_addresses.lock().unwrap_or_else(|p| p.into_inner()),
                            addresses,
                        );
                        if learned { wake(Wake::AgentAddresses); }
                    },
                    ServerMessage::ChatSchedule { chat_id, generation, schedule: outline } if chat_id == id => {
                        let changed = schedule.lock().unwrap_or_else(|p| p.into_inner())
                            .observe(generation, outline);
                        if changed { wake(Wake::Schedule); }
                    },
                    ServerMessage::ChatSideAnswer { chat_id, answer } if chat_id == id => {
                        wake(Wake::SideAnswer(answer));
                    },
                    ServerMessage::Response { response: ServerResponse::ChatSnapshot { chat_id, snapshot: update } } if chat_id == id => {
                        read_pending = false;
                        unanswered = None;
                        if let Some(update) = update {
                            resync = false;
                            user_item_seen.fetch_or(update.items.iter().any(|item| item.role == super::Role::User), Ordering::AcqRel);
                            let resident = publication.replace(update, &body_requested, true, false);
                            let state = publication.current.load();
                            tracing::trace!(target: "cagents::memory", process_id = std::process::id(), owner = "chat_client", chat_id = %id,
                                resident_bytes = state.snapshot.transcript_bytes());
                            if resident != Some(true) && body_requested.load(Ordering::Acquire) {
                                resync = true; read_again = true;
                            }
                            if visible.load(Ordering::Acquire) { wake(Wake::Changed); }
                        } else if body_requested.load(Ordering::Acquire) && !publication.current.load().resident {
                            // A conditional read was already in flight at hide.
                            // Its unchanged response cannot hydrate an evicted base.
                            resync = true;
                            read_again = true;
                        }
                    },
                    ServerMessage::Response { response: ServerResponse::ChatUpdate { chat_id, update } } if chat_id == id => {
                        read_pending = false;
                        unanswered = None;
                        let (base, revision) = publication.capture();
                        let observed_user = update.changes.iter().any(|change| {
                            let (super::presentation::ItemChange::Replace(item) | super::presentation::ItemChange::Append { item, .. }) = change;
                            item.role == super::Role::User
                        });
                        let retain_body = body_requested.load(Ordering::Acquire) && base.resident;
                        // Validate the full transaction before allowing a metadata
                        // fallback. A failed full patch never publishes just its clock.
                        let derived = if retain_body {
                            let candidates = append::Lineage::candidates(&update, &base.snapshot);
                            update.apply(&base.snapshot).map(|next| {
                                let mut lineage = base.lineage.clone(); lineage.record(candidates, &base.snapshot, &next);
                                let full = Publication::next(&base, next, true, lineage);
                                let metadata = full.hidden.as_ref().unwrap().clone();
                                (Some(full), metadata)
                            })
                        } else {
                            update.metadata_for(&base.snapshot).map(|mut metadata| {
                                metadata.evict_transcript();
                                (None, Publication::next(&base, metadata, false, append::Lineage::default()))
                            })
                        };
                        let committed = derived.map(|(full, metadata)| {
                            #[cfg(test)]
                            if full.is_some() { tests::pause_before_publication(id); }
                            publication.publish(&base, revision, &body_requested, full, metadata, false)
                        });
                        let accepted = matches!(committed, Ok(Some(_)));
                        user_item_seen.fetch_or(accepted && observed_user, Ordering::AcqRel);
                        let resident = publication.current.load().resident;
                        if !accepted || (body_requested.load(Ordering::Acquire) && !resident) {
                            resync = true; read_again = true;
                        } else if visible.load(Ordering::Acquire) { wake(Wake::Changed); }
                        let state = publication.current.load();
                        tracing::trace!(target: "cagents::memory", process_id = std::process::id(), owner = "chat_client", chat_id = %id,
                            resident_bytes = state.snapshot.transcript_bytes());
                    },
                    ServerMessage::Error(error)
                        if read_pending && sent_read.overtaken(envelope.request_id, &error, &wire) =>
                    {
                        // The daemon refused a read that a hide overtook, so
                        // a kept body is not marked with an error it no
                        // longer has. If the chat is visible again by now,
                        // read again; otherwise showing it will.
                        read_pending = false;
                        read_again = true;
                    },
                    ServerMessage::Error(error) => {
                        read_pending = false;
                        // The failure is this reader's, not the daemon's:
                        // the next read asks for everything, so an unchanged
                        // conversation still replaces it.
                        resync = true;
                        // A busy agent's process misses a read now and then,
                        // and the daemon asks for another shortly. Keep
                        // showing the conversation until it has missed them
                        // for a while.
                        let quiet = error.retryable
                            && super::failure::actor_transport::timed_out(&error.message).is_some()
                            && {
                                // Misses far apart, as across a while hidden,
                                // start a new grace.
                                let now = Instant::now();
                                let (since, _) = unanswered
                                    .filter(|(_, last)| now.duration_since(*last) < UNANSWERED_GRACE * 2)
                                    .unwrap_or((now, now));
                                unanswered = Some((since, now));
                                now.duration_since(since) < UNANSWERED_GRACE
                            };
                        if !quiet { loop {
                            let (base, revision) = publication.capture();
                            let mut snapshot = (*base.snapshot).clone();
                            if error.code.legacy_code() == ipc::ProtocolErrorCode::TerminalUnavailable { snapshot.ready = false; }
                            snapshot.error = Some(error.message.clone());
                            let mut proposed = Some(if base.resident {
                                Publication::resident(snapshot, base.clock, base.lineage.clone(), base.source_thread.clone())
                            } else {
                                Publication::owned(snapshot, base.clock, false, append::Lineage::default(), None, base.source_thread.clone())
                            });
                            let (old, current) = {
                                let current_revision = publication.commit.lock().unwrap_or_else(|p| p.into_inner());
                                let current = publication.current.load_full();
                                let old = if current_revision.revision == revision && Arc::ptr_eq(&base, &current) { Some(publication.current.swap(proposed.take().unwrap())) } else { None };
                                (old, current)
                            };
                            let applied = old.is_some(); drop(old); drop(current);
                            if applied { break; }
                        }
                        wake(Wake::Changed); }
                    },
                    ServerMessage::HostShuttingDown => break "Chat daemon is shutting down".into(),
                    ServerMessage::Response { .. } => {},
                    _ => break "Unexpected native chat protocol frame".into(),
                }
                if read_again && !read_pending && visible.load(Ordering::Acquire) {
                    let after_generation = {
                        let state = publication.current.load();
                        (!resync && (state.resident || !body_requested.load(Ordering::Acquire))).then_some(state.snapshot.generation)
                    };
                    match transmit_read(&wire, &proof, next.fetch_add(1, Ordering::Relaxed), ClientRequest::ChatRead { chat_id: id, after_generation }) {
                        Ok(sent) => { read_pending = sent.is_some(); read_again = sent.is_none(); sent_read = sent.unwrap_or(sent_read); }
                        Err(error) => break error,
                    }
                }
            },
            };
            alive.store(false, Ordering::Release);
            {
                let mut activity = activity.lock().unwrap_or_else(|p| p.into_inner());
                activity.state = ActivityState::Unknown;
                activity.pending = false;
            }
            let _=visibility_stop.try_send(());
            for (_, reply) in std::mem::take(&mut *pending.lock().unwrap_or_else(|p| p.into_inner())) {
                reply.disconnected(&failure);
            }
            for (_,reply) in std::mem::take(&mut *file_pending.lock().unwrap_or_else(|p|p.into_inner())) {
                let _=reply.try_send(Err(failure.clone()));
            }
            for (_,reply) in std::mem::take(&mut *text_copy_pending.lock().unwrap_or_else(|p|p.into_inner())) {
                let _=reply.try_send(Err(failure.clone()));
            }
            wake(Wake::Disconnected(failure));
        }).map_err(|e| e.to_string())?;
        *inner.reader.lock().unwrap_or_else(|p| p.into_inner()) = Some(worker);
        Ok(Self { inner })
    }
    /// The durable descriptor for this chat, with the conversation the
    /// provider has confirmed.
    ///
    /// A conversation the provider has not named yet is not evidence that the
    /// saved one is gone: a start that is still loading reports nothing, and
    /// so does one that failed to resume. Overwriting the saved identifier
    /// with that absence would leave the card with nothing to resume on its
    /// next attempt, which is how a single failed restore used to turn a
    /// recoverable conversation into a permanently blank one.
    pub fn session(&self) -> Session {
        let mut session = self.inner.session.clone();
        let snapshot = self.snapshot();
        if let Some(id) = snapshot.session_id.clone() {
            session.launch.session_id = Some(id);
        }
        session.learn_native_continuity(&snapshot.native_continuity);
        session
    }
    /// The identity negotiated by ChatAttached, before snapshot projection.
    /// A read-only reader cannot move to another conversation after attachment.
    pub fn attached_session_id(&self) -> Option<&str> {
        self.inner.session.launch.session_id.as_deref()
    }
    pub fn upgrade_recovery(&self) -> Option<&(Session, Session)> {
        self.inner
            .upgrade_recovery
            .as_ref()
            .map(|recovery| &recovery.sessions)
    }
    /// The saved card whose stranded retained owner this successor replaces,
    /// when the daemon proved that owner gone and prepared a resume.
    pub fn resumed_from(&self) -> Option<&Session> {
        self.inner.resumed_from.as_ref()
    }
    pub fn authenticated_upgrade_recovery(&self) -> Option<&UpgradeRecovery> {
        self.inner.upgrade_recovery.as_ref()
    }
    pub fn is_connected(&self) -> bool {
        self.inner.alive.load(Ordering::Acquire)
    }

    pub fn snapshot(&self) -> Arc<Snapshot> {
        self.inner.publication.current.load().snapshot.clone()
    }
    pub(crate) fn snapshot_with_clock(&self) -> (Arc<Snapshot>, Option<SourceClock>) {
        let state = self.inner.publication.current.load();
        (state.snapshot.clone(), state.clock)
    }

    /// Control metadata for a hidden runtime, without borrowing its body.
    /// A disconnected client's final publication must remain readable instead.
    pub fn hidden_snapshot_with_clock(&self) -> Option<(Arc<Snapshot>, Option<SourceClock>)> {
        let (mut snapshot, clock) = self.snapshot_with_clock();
        if !self.inner.alive.load(Ordering::Acquire) {
            return None;
        }
        Arc::make_mut(&mut snapshot).evict_transcript();
        Some((snapshot, clock))
    }

    pub fn has_observed_user_item(&self) -> bool {
        self.inner.user_item_seen.load(Ordering::Acquire)
    }

    /// A prompt receipt can precede its first transcript publication. Either
    /// authenticated observation forbids offering that prompt as an unsent draft.
    pub fn has_accepted_user_input(&self) -> bool {
        self.has_observed_user_item() || self.inner.prompt_accepted.load(Ordering::Acquire)
    }

    /// A renderable publication, absent until a hidden client's full history
    /// has been rehydrated. Metadata-only generations must never clear a
    /// runtime's scroll/disclosure state as if they were empty conversations.
    pub fn resident_snapshot_with_clock(&self) -> Option<(Arc<Snapshot>, Option<SourceClock>)> {
        let state = self.inner.publication.current.load();
        state
            .resident
            .then(|| (state.snapshot.clone(), state.clock))
    }

    #[cfg(any(test, feature = "test-support"))]
    fn install_snapshot_for_test(&self, update: Snapshot) {
        self.inner.user_item_seen.fetch_or(
            update
                .items
                .iter()
                .any(|item| item.role == super::Role::User),
            Ordering::AcqRel,
        );
        let (base, revision) = self.inner.publication.capture();
        let full = Publication::next(&base, update, true, append::Lineage::default());
        let metadata = full.hidden.as_ref().unwrap().clone();
        self.inner.publication.publish(
            &base,
            revision,
            &self.inner.body_requested,
            Some(full),
            metadata,
            false,
        );
    }

    /// Drains one coalesced activity edge without touching presentation state.
    pub fn take_activity(&self) -> ActivityState {
        let mut activity = self
            .inner
            .activity
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        activity.take()
    }
    /// How the provider addresses this conversation's subagents, by address,
    /// with the ID its snapshot lists each under.
    pub fn agent_addresses(&self) -> AgentAddresses {
        self.inner
            .agent_addresses
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }
    /// What the provider will run in this conversation by itself, as the
    /// daemon last said: its outline, without what each job asks (see
    /// [`super::Schedule::outline`]).
    pub fn schedule(&self) -> super::Schedule {
        self.inner
            .schedule
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .schedule
            .clone()
    }
    /// The usage limit that stops this conversation, as the daemon last
    /// judged it.
    pub fn limit(&self) -> Option<crate::agent_execution::directory::UsageLimit> {
        self.inner
            .limit
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }
    /// Drains what the provider reported about the account this chat runs
    /// on, oldest first.
    pub fn take_account_usage(&self) -> Vec<(LiveReport, u64)> {
        self.inner
            .account_usage
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .reports
            .drain(..)
            .collect()
    }
    pub fn take_observed(&self) -> bool {
        self.inner
            .observed
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
    }
    pub fn proof(&self) -> Option<HostSessionProof> {
        Some(self.inner.proof.clone())
    }
    fn lock_pending_reply<'a, T>(
        &self,
        replies: &'a Mutex<BTreeMap<u64, T>>,
        disconnected: &'static str,
    ) -> Result<MutexGuard<'a, BTreeMap<u64, T>>, &'static str> {
        #[cfg(test)]
        tests::pause_before_reply_admission();
        let pending = replies.lock().unwrap_or_else(|p| p.into_inner());
        // The reader marks the connection dead before draining this same map.
        // Check under its lock so no request can register after the drain.
        if !self.is_connected() {
            return Err(disconnected);
        }
        Ok(pending)
    }

    fn request_response(
        &self,
        request: ClientRequest,
    ) -> Result<Option<crate::model::TerminalSession>, StartFailure> {
        let disconnected = "Chat is disconnected; exact reattachment is required";
        if !self.is_connected() {
            return Err(disconnected.into());
        }
        let awaits_prompt_receipt = match &request {
            ClientRequest::ChatCommand { command, .. }
            | ClientRequest::ChatDeliver { command, .. } => {
                command.awaits_prompt_receipt(self.inner.session.launch.provider)
            }
            _ => false,
        };
        let id = self.inner.next.fetch_add(1, Ordering::Relaxed);
        let (reply, response) = crossbeam_channel::bounded(1);
        {
            let mut pending = self.lock_pending_reply(&self.inner.pending, disconnected)?;
            if pending.len() >= 64 {
                return Err("Chat client command capacity reached".into());
            }
            pending.insert(
                id,
                PendingCommand {
                    awaits_prompt_receipt,
                    prompt: matches!(
                        &request,
                        ClientRequest::ChatCommand {
                            command: Command::Prompt { .. },
                            ..
                        } | ClientRequest::ChatDeliver {
                            command: Command::Prompt { .. },
                            ..
                        }
                    ),
                    reply,
                },
            );
        }
        let result = transmit(&self.inner.wire, &self.inner.proof, id, request)
            .map_err(|error| {
                if awaits_prompt_receipt {
                    super::failure::delivery::LOST_DELIVERY_OUTCOME.into()
                } else {
                    StartFailure::from(error)
                }
            })
            .and_then(|()| {
                response
                    .recv_timeout(Duration::from_secs(40))
                    .map_err(|_| {
                        if awaits_prompt_receipt {
                            super::failure::delivery::LOST_DELIVERY_OUTCOME
                        } else {
                            "Chat request acknowledgement timed out; do not retry blindly"
                        }
                    })?
            });
        self.inner
            .pending
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&id);
        result
    }
    fn request(&self, request: ClientRequest) -> Result<(), String> {
        self.request_response(request)
            .map(|_| ())
            .map_err(|failure| failure.message)
    }

    /// The daemon retains and replays the resulting terminal across lost replies.
    /// Credentials stay entirely within the host's native/PTY execution context.
    pub fn return_terminal(&self) -> Result<crate::model::TerminalSession, StartFailure> {
        let terminal = self
            .request_response(ClientRequest::ChatReturnTerminal {
                chat_id: self.inner.id,
            })?
            .ok_or("Daemon did not return the exact replacement terminal")?;
        if terminal.continuity.live_proof().as_ref() != Some(&self.inner.proof) {
            return Err("Replacement terminal has no matching daemon ownership proof".into());
        }
        Ok(terminal)
    }
    /// Read immutable cached edit data on this connection's own reply channel.
    /// Call off the UI thread; no watch publication or provider state is mutated.
    pub fn file_changes(&self, command: Command) -> Result<super::FileChangeReply, String> {
        if !command.queries_file_changes() {
            return Err("Expected a file changes cache query".into());
        }
        let disconnected = "Chat is disconnected; retained file pages remain readable";
        if !self.is_connected() {
            return Err(disconnected.into());
        }
        let id = self.inner.next.fetch_add(1, Ordering::Relaxed);
        let (reply, response) = crossbeam_channel::bounded(1);
        {
            let mut pending = self.lock_pending_reply(&self.inner.file_pending, disconnected)?;
            if pending.len() >= 64 {
                return Err("File changes request capacity reached".into());
            }
            pending.insert(id, reply);
        }
        let result = transmit(
            &self.inner.wire,
            &self.inner.proof,
            id,
            ClientRequest::ChatCommand {
                chat_id: self.inner.id,
                command,
            },
        )
        .and_then(|()| {
            response
                .recv_timeout(Duration::from_secs(40))
                .map_err(|_| "File changes request timed out".to_string())?
        });
        self.inner
            .file_pending
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&id);
        result
    }
    /// Assemble one immutable logical body over this connection's own replies.
    /// Call off the UI thread: all pages share one total deadline and never
    /// publish snapshots or dispatch commands to the provider.
    pub fn copy_text(&self, source: super::TextCopySource) -> Result<String, String> {
        let deadline = Instant::now() + TEXT_COPY_TIMEOUT;
        if source.bytes > super::TEXT_COPY_LIMIT_BYTES as u64 {
            return Err("Text copy exceeds the supported byte limit".into());
        }
        let _reservation = self.reserve_text_copy()?;
        let mut text = String::new();
        text.try_reserve_exact(source.bytes as usize)
            .map_err(|_| "Could not allocate text copy buffer".to_string())?;
        self.visit_text_copy_pages(
            source,
            || deadline,
            |page| {
                text.push_str(page);
                true
            },
        )?;
        Ok(text)
    }

    /// Read a saved conversation prefix a page at a time without assembling
    /// it in memory. Call off the UI thread. Returning false cancels the read
    /// with an error, so only success indicates the whole prefix was visited.
    pub fn visit_conversation_text_pages(
        &self,
        source: super::TextCopySource,
        visit: impl FnMut(&str) -> bool,
    ) -> Result<(), String> {
        if source.scope != super::TextCopyScope::Conversation {
            return Err(super::TEXT_COPY_UNAVAILABLE.into());
        }
        let _reservation = self.reserve_text_copy()?;
        self.visit_text_copy_pages(source, || Instant::now() + TEXT_COPY_TIMEOUT, visit)
    }

    fn reserve_text_copy(&self) -> Result<TextCopyReservation<'_>, String> {
        self.inner
            .text_copies
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |count| {
                (count < 2).then_some(count + 1)
            })
            .map_err(|_| "Text copy request capacity reached".to_string())?;
        Ok(TextCopyReservation(&self.inner.text_copies))
    }

    fn visit_text_copy_pages(
        &self,
        source: super::TextCopySource,
        deadline: impl Fn() -> Instant,
        mut visit: impl FnMut(&str) -> bool,
    ) -> Result<(), String> {
        let disconnected = "Chat is disconnected; text copy is unavailable";
        let mut offset = 0;
        loop {
            let deadline = deadline();
            if !self.is_connected() {
                return Err(disconnected.into());
            }
            text_copy_remaining(deadline)?;
            let id = self.inner.next.fetch_add(1, Ordering::Relaxed);
            let (reply, response) = crossbeam_channel::bounded(1);
            {
                let mut pending =
                    self.lock_pending_reply(&self.inner.text_copy_pending, disconnected)?;
                pending.insert(id, reply);
            }
            let result = transmit_text_copy(
                &self.inner.wire,
                &self.inner.proof,
                id,
                ClientRequest::ChatCommand {
                    chat_id: self.inner.id,
                    command: Command::ReadTextCopy {
                        source: source.clone(),
                        offset,
                    },
                },
                deadline,
            )
            .and_then(|()| {
                response
                    .recv_timeout(text_copy_remaining(deadline)?)
                    .map_err(|_| "Text copy request timed out or disconnected".to_string())?
            });
            self.inner
                .text_copy_pending
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(&id);
            let page = result?;
            text_copy_remaining(deadline)?;
            offset = text_copy_page_end(&source, offset, &page)?;
            if !visit(&page.text) {
                return Err("Text copy read cancelled".into());
            }
            if page.done {
                return Ok(());
            }
        }
    }
    pub fn send(&self, command: Command) -> Result<(), String> {
        self.request(ClientRequest::ChatCommand {
            chat_id: self.inner.id,
            command,
        })
    }
    /// Sends `command` once under `key`, as [`ClientRequest::ChatDeliver`]
    /// describes, so that sending it again after an unknown outcome cannot
    /// deliver it twice.
    pub fn send_once(&self, command: Command, key: super::DeliveryKey) -> Result<(), String> {
        self.send_once_with_receipt(command, key)
            .map_err(|failure| failure.message)
    }

    /// Keeps the daemon's admission classification with a refused delivery.
    pub fn send_once_with_receipt(
        &self,
        command: Command,
        key: super::DeliveryKey,
    ) -> Result<(), StartFailure> {
        self.request_response(ClientRequest::ChatDeliver {
            chat_id: self.inner.id,
            command,
            delivery: key,
        })
        .map(|_| ())
    }
    pub fn known_append(&self, previous: &Arc<super::Item>, current: &Arc<super::Item>) -> bool {
        self.inner
            .publication
            .current
            .load()
            .lineage
            .proves(previous, current)
    }

    /// Validated observation-time changes preserve the exact action owner.
    pub fn known_timestamp_update(
        &self,
        previous: &Arc<super::Item>,
        current: &Arc<super::Item>,
    ) -> bool {
        self.inner
            .publication
            .current
            .load()
            .lineage
            .proves_timestamp(previous, current)
    }

    pub fn set_visible(&self, visible: bool) -> Result<(), String> {
        self.set_interest(visible, visible)
    }

    /// Keep control notifications flowing for queued commands without keeping
    /// renderable history resident in an offscreen UI card.
    pub fn set_interest(&self, interested: bool, retain_body: bool) -> Result<(), String> {
        self.update_interest(
            interested,
            retain_body,
            retain_body.then_some(BodyOwner::Client),
        )
    }

    /// The caller now owns an already projected, readable source window. Release
    /// this client's raw body even if its reader died before the UI saw its wake.
    /// A late final frame still supplies identity/control state, but cannot take
    /// body ownership back. A later live body request restores normal ownership.
    pub fn hand_off_source_body(&self) -> Result<(), String> {
        self.update_interest(false, false, Some(BodyOwner::FrozenProjection))
    }

    fn update_interest(
        &self,
        interested: bool,
        retain_body: bool,
        body_owner: Option<BodyOwner>,
    ) -> Result<(), String> {
        let handoff = body_owner == Some(BodyOwner::FrozenProjection);
        if !handoff && !self.inner.alive.load(Ordering::Acquire) {
            return Err("Chat is disconnected".into());
        }
        let changed = self.inner.visible.swap(interested, Ordering::AcqRel) != interested;
        let (old, current, result) = {
            let mut revision = self
                .inner
                .publication
                .commit
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let current = self.inner.publication.current.load_full();
            if !handoff && !self.inner.alive.load(Ordering::Acquire) {
                (None, current, Err("Chat is disconnected"))
            } else {
                let owner_changed = body_owner.is_some_and(|owner| {
                    let changed = revision.body_owner != owner;
                    revision.body_owner = owner;
                    changed
                });
                let body_changed = self
                    .inner
                    .body_requested
                    .swap(retain_body, Ordering::AcqRel)
                    != retain_body
                    || owner_changed;
                if body_changed {
                    revision.revision = revision
                        .revision
                        .checked_add(1)
                        .expect("chat body-policy revision exhausted");
                }
                let (old, published_resident, published_generation) = if !retain_body {
                    match current.hidden.as_ref() {
                        Some(metadata) => (
                            Some(self.inner.publication.current.swap(metadata.clone())),
                            metadata.resident,
                            metadata.snapshot.generation,
                        ),
                        None => (None, current.resident, current.snapshot.generation),
                    }
                } else {
                    (None, current.resident, current.snapshot.generation)
                };
                let observation = (
                    revision.revision,
                    published_resident,
                    published_generation,
                    old.is_some(),
                );
                (old, current, Ok((body_changed, observation)))
            }
        };
        // No retry, allocation, Snapshot/lineage cloning or destruction under
        // the gate. Show keeps the body-free node until fresh hydration arrives.
        drop(old);
        drop(current);
        let (
            body_changed,
            (revision, published_resident, published_generation, metadata_installed),
        ) = result.map_err(str::to_owned)?;
        if changed || body_changed {
            // This is the publication installed by this policy transaction,
            // not a receipt for other aliases or retirement-queue completion.
            tracing::trace!(target: "cagents::memory", process_id = std::process::id(),
                owner = "chat_client_policy", chat_id = %self.inner.id,
                requested_interested = interested, requested_retain_body = retain_body,
                policy_revision = revision, published_generation, published_resident,
                metadata_installed);
        }
        if !self.inner.alive.load(Ordering::Acquire) {
            return Err("Chat is disconnected".into());
        }
        if interested && (changed || body_changed) {
            // Controls can use retained metadata immediately. The visibility
            // notification triggers an unconditional read for evicted history,
            // even if the idle daemon's generation has not changed.
            (self.inner.wake)(Wake::Changed);
        }
        // Visibility is replaceable state, not an ordered provider frame. Coalesce
        // transitions without socket IO or acknowledgement waits on the UI thread.
        self.inner
            .presence
            .visibility
            .store(true, Ordering::Release);
        self.notify_presence()
    }
    /// Tells the daemon whether this window holds follow-ups the person
    /// wrote for the chat's next turn, which its provider has no queue to
    /// take, so its courier starts no turn ahead of them. Cheap to call on
    /// every change of the window: only a change reaches the daemon, from
    /// the worker, never from the caller's thread.
    pub fn set_holds_followups(&self, held: bool) -> Result<(), String> {
        if self
            .inner
            .presence
            .holds_followups
            .swap(held, Ordering::AcqRel)
            == held
        {
            return Ok(());
        }
        self.notify_presence()
    }
    fn notify_presence(&self) -> Result<(), String> {
        match self.inner.visibility_tx.try_send(()) {
            Ok(()) | Err(crossbeam_channel::TrySendError::Full(())) => Ok(()),
            Err(crossbeam_channel::TrySendError::Disconnected(())) => {
                Err("Chat visibility worker disconnected".into())
            }
        }
    }
    /// Fence pending wakes and wire frames synchronously, before scheduling IO.
    /// Neither acknowledgement phase changes visibility or reads presentation.
    pub fn begin_acknowledgement(&self) -> u64 {
        self.inner
            .observed
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .begin_acknowledgement()
    }
    pub fn acknowledge_updates(&self, epoch: u64) -> Result<(), String> {
        self.request(ClientRequest::ChatAcknowledge {
            chat_id: self.inner.id,
            epoch,
        })
    }
    /// Explicitly interrupts active work, waits for shutdown, then closes the owned provider pipe.
    /// Dropping the handle instead only detaches and leaves provider work running.
    /// On success, `snapshot()` contains the final provider identity/state before
    /// the daemon frees this explicitly closed chat's transcript cache.
    pub fn close(&self) -> Result<(), String> {
        self.request(ClientRequest::ChatClose {
            chat_id: self.inner.id,
        })
    }
}

/// Retire replay evidence only after every durable reference owned by this GUI
/// has been replaced and saved. This never starts a daemon or a provider process.
/// Retrying a lost acknowledgement is harmless.
/// Results correspond to the input order. A rejected terminal does not block
/// other receipts, and a missing daemon has no in-memory receipts to retire.
pub fn acknowledge_terminal_handoffs(
    terminals: &[crate::model::TerminalSession],
) -> Vec<Result<(), String>> {
    if terminals.is_empty() {
        return Vec::new();
    }
    let socket = match ipc::daemon_socket_path() {
        Ok(socket) => socket,
        Err(error) => return vec![Err(error.to_string()); terminals.len()],
    };
    acknowledge_terminal_handoffs_on(crate::control::ControlClient::connect(&socket), terminals)
}

fn acknowledge_terminal_handoffs_on(
    connection: Result<crate::control::ControlClient, crate::control::ControlError>,
    terminals: &[crate::model::TerminalSession],
) -> Vec<Result<(), String>> {
    use crate::control::ControlError;

    let mut client = match connection {
        Ok(client) => client,
        Err(ControlError::Connect(error))
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            ) =>
        {
            return vec![Ok(()); terminals.len()];
        }
        Err(error) => return vec![Err(error.to_string()); terminals.len()],
    };
    let mut connection_failure: Option<String> = None;
    terminals
        .iter()
        .map(|terminal| {
            // Exited descriptors have no live proof; their saved UUID retires only
            // a matching receipt and never authorizes execution.
            if let Some(expected) = terminal.continuity.live_proof() {
                if !expected.is_complete() {
                    return Err(
                        "Terminal handoff acknowledgement has an incomplete daemon proof".into(),
                    );
                }
                // A different, proven daemon never held this in-memory receipt.
                if &expected != client.proof() {
                    return Ok(());
                }
            }
            if let Some(error) = &connection_failure {
                return Err(error.clone());
            }
            match client.commit_terminal_handoff(terminal.id) {
                Ok(()) => Ok(()),
                Err(error) => {
                    // A correlated refusal leaves the stream in step. Transport
                    // and protocol failures may not; never reuse that connection.
                    if !matches!(error, ControlError::Remote { .. }) {
                        connection_failure = Some(error.to_string());
                    }
                    Err(error.to_string())
                }
            }
        })
        .collect()
}

/// Running and starting daemon chats, including detached sessions. Never starts a daemon.
pub fn inventory() -> Result<Vec<Session>, String> {
    let socket = ipc::daemon_socket_path().map_err(|e| e.to_string())?;
    let mut client = match crate::control::ControlClient::connect(&socket) {
        Ok(client) => client,
        Err(crate::control::ControlError::Connect(error))
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            ) =>
        {
            return Ok(Vec::new());
        }
        Err(error) => return Err(error.to_string()),
    };
    client.list_chats().map_err(|e| e.to_string())
}
impl Drop for Inner {
    fn drop(&mut self) {
        let Some(retired) = self.owned.take() else {
            return;
        };
        // Socket EOF unregisters the subscription, never stops the daemon's actor.
        retired.payload.alive.store(false, Ordering::Release);
        let _ = retired.payload.visibility_tx.try_send(());
        let _ = retired.payload.cancel.shutdown(Shutdown::Both);
        self.retirement.enqueue(RetirementJob::Client(retired));
    }
}

/// Daemon handshakes for chat-client tests here and in the UI crate.
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod fixture {
    use super::*;

    pub fn host_proof(incarnation: &str) -> HostSessionProof {
        use crate::model::{BootId, HostIncarnation, HostSessionId};
        HostSessionProof {
            host_session_id: HostSessionId::new("session"),
            boot_id: BootId::new("boot"),
            host_incarnation: HostIncarnation::new(incarnation),
        }
    }

    pub fn restore_with_lineage(
        session: Session,
        resolved: Option<Session>,
        answer: impl FnOnce(ClientRequest) -> ServerMessage + Send + 'static,
    ) -> Result<ClientHandle, StartFailure> {
        restore_with_lineage_on(session, resolved, false, answer)
    }

    /// Restores through a scripted peer. With `stay_open` the peer keeps the
    /// attachment open after the handshake, as a daemon does, until the
    /// handle closes its end; otherwise it closes. The open peer accepts only
    /// visibility and follow-up holds, so a test that waits on any other
    /// request's reply times out.
    pub fn restore_with_lineage_on(
        session: Session,
        resolved: Option<Session>,
        stay_open: bool,
        answer: impl FnOnce(ClientRequest) -> ServerMessage + Send + 'static,
    ) -> Result<ClientHandle, StartFailure> {
        use crate::terminal_ipc::{ProtocolError, ProtocolErrorCode};
        let live = resolved
            .as_ref()
            .and_then(|session| session.proof.clone())
            .unwrap_or_else(|| host_proof("live"));
        let (client, mut server) = UnixStream::pair().unwrap();
        let proof = live.clone();
        let (handshaken, handshake) = std::sync::mpsc::channel();
        let worker = thread::spawn(move || {
            server
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            server
                .set_write_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut codec = FrameCodec::new(ipc::MAX_FRAME_BYTES);
            let respond = |codec: &mut FrameCodec, server: &mut UnixStream, id, message| {
                codec
                    .write(
                        server,
                        &ServerEnvelope {
                            version: PROTOCOL_VERSION,
                            request_id: Some(id),
                            proof: proof.clone(),
                            message,
                        },
                    )
                    .unwrap();
            };
            let connect: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
            respond(
                &mut codec,
                &mut server,
                connect.request_id,
                ServerMessage::Response {
                    response: ServerResponse::Connected {
                        proof: proof.clone(),
                        resumed: Vec::new(),
                    },
                },
            );
            let lineage: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
            respond(
                &mut codec,
                &mut server,
                lineage.request_id,
                resolved.map_or_else(
                    || {
                        ServerMessage::Error(ProtocolError::new(
                            ProtocolErrorCode::TerminalUnavailable,
                            "No durable upgrade replacement exists for this native chat",
                            false,
                        ))
                    },
                    |session| ServerMessage::Response {
                        response: ServerResponse::UpgradeChatResolved { session },
                    },
                ),
            );
            let start: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
            respond(
                &mut codec,
                &mut server,
                start.request_id,
                answer(start.request),
            );
            let _ = handshaken.send(());
            if !stay_open {
                return;
            }
            let _ = server.set_read_timeout(None);
            // Accept the attachment's routine admissions as a daemon does.
            // Leave anything else pending: an answer the fixture cannot give
            // would publish a failure no daemon produces.
            while let Ok(Some(request)) = codec.read::<ClientEnvelope>(&mut server) {
                if !matches!(
                    request.request,
                    ClientRequest::ChatVisibility { .. } | ClientRequest::ChatHoldsFollowups { .. }
                ) {
                    continue;
                }
                let accepted = ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: Some(request.request_id),
                    proof: proof.clone(),
                    message: ServerMessage::Response {
                        response: ServerResponse::Accepted,
                    },
                };
                if codec.write(&mut server, &accepted).is_err() {
                    break;
                }
            }
        });
        let result = ClientHandle::connect_on(
            crate::device::registry().primary(),
            client,
            session,
            Intent::Restore,
            None,
            false,
            None,
            None,
            None,
            |_| {},
        );
        // A handshake assertion failure ends the worker before it reports.
        // A closing peer has closed its socket once this returns.
        if !stay_open || handshake.recv().is_err() {
            worker.join().unwrap();
        }
        result
    }
}

#[cfg(test)]
mod antigravity_resume_tests;
#[cfg(test)]
mod tests;
