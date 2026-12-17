//! Shared control client and command contracts used by the CLI, UI and daemon.
use std::{
    collections::{BTreeSet, VecDeque},
    fs, io,
    os::{
        fd::{AsFd, AsRawFd},
        unix::net::UnixStream,
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::{
    agent_execution::Authority,
    model::{HostSessionProof, TerminalId, TerminalSession},
    terminal::{
        self, TerminalSpawnOptions,
        ipc::{
            ClientEnvelope, ClientRequest, FrameError, PROTOCOL_VERSION, ProtocolError,
            ProtocolErrorCode, ResumeCursor, SHUTDOWN_VERSION, SUPPRESS_GRID_REPLAY,
            ServerEnvelope, ServerMessage, ServerResponse, ShutdownCapability, ShutdownOperation,
            ShutdownOutcome, ShutdownPreflight, TerminalDescriptor, TerminalSnapshot,
            TerminalVisibility,
            client_session::{DeadlineReader, DeadlineWriter, connect_until},
            read_frame, write_frame,
        },
    },
    workspace_model::{ModelEdit, ModelProject, WorkspaceModel, canonical_repository},
};

mod agent_client;
pub use agent_client::Received;
mod automation_client;
mod command_client;
#[cfg(test)]
mod device_peer_tests;
pub mod grammar;
mod handshake;
#[cfg(any(test, feature = "ui", feature = "test-support"))]
pub(crate) mod invocation;
mod launch;
mod named_client;
pub mod transcript_output;

#[cfg(test)]
use handshake::HandshakePolicy;
#[cfg(all(feature = "ui", target_os = "linux"))]
pub(crate) use launch::ui_recovery_deadline;
pub use launch::{
    MAX_UI_LAUNCH_HANDSHAKE_BYTES, spawn_ui_process, staged_editor_executable, staged_ui_executable,
};
#[cfg(target_os = "linux")]
pub(crate) use launch::{read_ui_launch_handshake, ui_launch_timeout};
pub use transcript_output::{Arrival, PlacedIn};

pub const IO_TIMEOUT: Duration = Duration::from_secs(5);
/// How long past an outside answer's expiry its sender waits for the
/// daemon's reply: longer than a session waits to confirm a command.
const ANSWER_CONFIRMATION: Duration = Duration::from_secs(15);
/// A complete paged inventory shares this budget, even while every page advances.
const TERMINAL_LIST_TIMEOUT: Duration = Duration::from_secs(30);

/// Maintenance can download and verify a full provider binary before replying.
const PROVIDER_MAINTENANCE_TIMEOUT: Duration = Duration::from_secs(5 * 60);
// Match the window's attachment budget, which gives the daemon time to
// publish and acknowledge a newly started holder.
const TERMINAL_SPAWN_REPLY_TIMEOUT: Duration =
    terminal::SPAWN_START_TIMEOUT.saturating_add(Duration::from_secs(10));
// A live close may outlast a slow commit or shared request at the daemon's fence
// before its own teardown. Timing out earlier would call that wait unresponsive.
const TERMINAL_CLOSE_TIMEOUT: Duration = Duration::from_secs(20);
// A window's claim may wait out another writer's slow commit to reach the
// registry. It retries in the background, so that wait is not an unresponsive
// daemon either.
const NOTIFICATION_PRESENCE_TIMEOUT: Duration = Duration::from_secs(20);
// An agent submission is answered only after its acceptance and its dispatch
// claim are durable. Each waits on an fsync, which a heavily loaded disk can
// hold for several seconds; that wait is not an unresponsive daemon.
const AGENT_SUBMIT_TIMEOUT: Duration = Duration::from_secs(30);
// A prompt or message for an agent whose process stopped first reopens its
// conversation, which waits for the provider to confirm it, then submits.
const AGENT_RESUME_TIMEOUT: Duration = Duration::from_secs(90);
// Close is acknowledged only after interruption and process teardown. Allow
// those grace periods plus time to schedule the worker and deliver its reply.
const CHAT_CLOSE_TIMEOUT: Duration = crate::chat::INTERRUPT_TIMEOUT
    .saturating_add(crate::chat::TERMINATE_GRACE)
    .saturating_add(Duration::from_secs(8));
// Retained-owner cleanup can retire both the native holder and its paired PTY.
/// Ending a lost conversation's processes gives each a grace period to stop,
/// then waits for them to be collected, for at most ten seconds in all.
const LOST_PROCESSES_TIMEOUT: Duration = Duration::from_secs(20);
const RETAINED_CHAT_CLOSE_TIMEOUT: Duration = Duration::from_secs(75);
const SNAPSHOT_RETRY_INTERVAL: Duration = Duration::from_millis(25);
/// A device streams the attachment replay, potentially including a full grid
/// and event history, over SSH. Keep the whole command bounded on that link.
const DEVICE_SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(30);
const WAIT_POLL_INTERVAL: Duration = Duration::from_millis(100);
/// How long a handshake with a device's daemon waits for its first answer,
/// which crosses SSH and may start the daemon.
pub(crate) const REMOTE_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);
/// The ordinary budget in force on this thread. A test that has to wait one
/// out lowers it for its own threads with [`ordinary_budget::quick`]; nothing
/// else can change it.
pub fn io_timeout() -> Duration {
    #[cfg(any(test, feature = "test-support"))]
    {
        ordinary_budget::current()
    }
    #[cfg(not(any(test, feature = "test-support")))]
    {
        IO_TIMEOUT
    }
}

#[cfg(any(test, feature = "test-support"))]
pub mod ordinary_budget {
    use std::cell::Cell;
    use std::time::Duration;

    /// Short enough that waiting one out costs little, and still long beside
    /// an in-process exchange.
    pub const QUICK: Duration = Duration::from_secs(1);

    thread_local! {
        static BUDGET: Cell<Duration> = const { Cell::new(super::IO_TIMEOUT) };
    }

    pub(super) fn current() -> Duration {
        BUDGET.get()
    }

    /// Lower the ordinary budget on this thread to [`QUICK`] until the guard
    /// drops. A client must be created and used on a thread holding it.
    #[must_use = "the budget is restored when the guard drops"]
    pub fn quick() -> impl Drop {
        struct Restore(Duration);
        impl Drop for Restore {
            fn drop(&mut self) {
                BUDGET.set(self.0);
            }
        }
        Restore(BUDGET.replace(QUICK))
    }
}
#[derive(Debug, Error)]
pub enum ControlError {
    #[error("could not connect to the daemon: {0}")]
    Connect(#[source] io::Error),
    #[error("could not configure the daemon connection: {0}")]
    Configure(#[source] io::Error),
    #[error(transparent)]
    Frame(#[from] FrameError),
    #[error("the daemon did not answer within {}", reply_budget(*timeout))]
    ReplyTimeout {
        timeout: Duration,
        #[source]
        error: FrameError,
    },
    #[error("the daemon closed the connection before responding")]
    ConnectionClosed,
    /// The request failed before it was written whole, so the daemon never
    /// read it, let alone acted on it.
    #[error(transparent)]
    NotSent(Box<ControlError>),
    #[error("daemon protocol version {actual} is unsupported; expected {PROTOCOL_VERSION}")]
    UnsupportedVersion { actual: u16 },
    #[error("the daemon returned an incomplete session proof")]
    IncompleteProof,
    #[error("the daemon response proof does not match the pinned session proof")]
    ProofMismatch,
    #[error("daemon response request ID {actual:?} does not match {expected}")]
    RequestIdMismatch { expected: u64, actual: Option<u64> },
    #[error("unexpected daemon message while waiting for {expected}: {actual}")]
    UnexpectedMessage {
        expected: &'static str,
        actual: &'static str,
    },
    #[error("unexpected daemon response while waiting for {expected}: {actual}")]
    UnexpectedResponse {
        expected: &'static str,
        actual: &'static str,
    },
    /// A busy refusal reads as the daemon's own sentence, without the
    /// rejected-with-a-code framing that makes it look like a fault: it is
    /// a wait-and-retry (`is_daemon_busy`), and nothing was admitted.
    #[error("{}", remote_display(*.code, .message, *.retryable))]
    Remote {
        code: ProtocolErrorCode,
        message: String,
        retryable: bool,
    },
    #[error("the daemon is dropping the connection ({code:?}): {message}")]
    ConnectionRejected {
        code: ProtocolErrorCode,
        message: String,
        retryable: bool,
    },
    #[error("daemon returned terminal {actual} for requested terminal {expected}")]
    TerminalMismatch {
        expected: TerminalId,
        actual: TerminalId,
    },
    #[error("timed out {phase} within the {} total budget for a terminal snapshot. Retrying may help.", reply_budget(*budget))]
    SnapshotTimeout {
        phase: &'static str,
        budget: Duration,
    },
    #[error("timed out listing the terminal inventory")]
    TerminalListTimeout,
    #[error("the daemon returned a terminal list page that does not follow the previous one")]
    StalledListPage,
    #[cfg(feature = "ui")]
    #[error("the window could not keep up with workspace changes during a daemon request")]
    WorkspaceObservationOverflow,
    #[cfg(feature = "ui")]
    #[error("the window could not keep up with terminal creations during a daemon request")]
    TerminalObservationOverflow,
    #[error("the shared window observer exhausted its request budget")]
    WindowObservationTimeout,
    #[cfg(feature = "ui")]
    #[error("the device did not answer before the read deadline")]
    DeviceReadTimeout,
    #[error("the daemon returned mismatched terminal lineage")]
    InvalidTerminalLineage,
    #[error("the daemon returned an invalid page for the retired input queue")]
    InvalidExitedQueuePage,
    #[error("timed out waiting for terminal {terminal_id} to contain {text:?}")]
    WaitTimeout {
        terminal_id: TerminalId,
        text: String,
    },
    #[error("the wait timeout is too large for the monotonic clock")]
    InvalidTimeout,
    #[error("daemon answered a full-snapshot request with an incremental one it could not resolve")]
    IncrementalSnapshot,
    #[error("shutdown request rejected: {0:?}")]
    ShutdownRejected(ShutdownOutcome),
    /// This computer or the device refused to let the calling session act on
    /// the device, for the reason the message gives.
    #[error("{0}")]
    DeviceAccess(String),
    #[error(transparent)]
    DeviceIdentity(#[from] crate::device::IdentityError),
}

/// Distinguishes failures before a complete ChatClose request was written
/// from failures that leave its outcome unconfirmed.
#[derive(Debug)]
pub(crate) struct ChatCloseError<E> {
    pub(crate) error: E,
    pub(crate) sent: bool,
}

impl<E> ChatCloseError<E> {
    pub(crate) fn not_sent(error: E) -> Self {
        Self { error, sent: false }
    }
}

pub fn remote_display(code: ProtocolErrorCode, message: &str, retryable: bool) -> String {
    if Refusal::from_class(crate::terminal_ipc::FailureClass::new(code, retryable)).is_some()
        || crate::agent_execution::concurrency::LimitReached::recognize(message, retryable)
            .is_some()
    {
        message.to_owned()
    } else {
        format!(
            "daemon rejected the request ({:?}): {message}",
            code.legacy_code()
        )
    }
}

impl ControlError {
    /// Whether an established socket closed while sending or receiving a frame.
    pub fn is_connection_closed(&self) -> bool {
        match self {
            Self::ConnectionClosed => true,
            Self::Frame(FrameError::Io(error)) => matches!(
                error.kind(),
                io::ErrorKind::BrokenPipe
                    | io::ErrorKind::ConnectionReset
                    | io::ErrorKind::ConnectionAborted
                    | io::ErrorKind::NotConnected
                    | io::ErrorKind::UnexpectedEof
            ),
            _ => false,
        }
    }

    /// Whether the daemon refused an exclusive request only because another
    /// operation held it past the request's deadline. Nothing was admitted,
    /// so the same request may be sent again.
    pub fn is_daemon_busy(&self) -> bool {
        self.refusal() == Some(Refusal::Busy)
    }

    pub fn failure_class(&self) -> Option<crate::terminal_ipc::FailureClass> {
        match self {
            Self::Remote {
                code, retryable, ..
            } => Some(crate::terminal_ipc::FailureClass::new(*code, *retryable)),
            _ => None,
        }
    }

    /// The daemon's refusal before it did anything, if this is one.
    pub fn refusal(&self) -> Option<Refusal> {
        self.failure_class().and_then(Refusal::from_class)
    }

    /// The daemon's own sentence for a person; every other failure as it stands.
    pub fn reason(self) -> String {
        match self {
            Self::Remote { message, .. } => message,
            other => other.to_string(),
        }
    }
}

#[derive(Clone, Copy)]
enum RequestDeadline {
    Request(Instant),
    TerminalList(Instant),
    TerminalAttachment(Instant),
    WindowObservation(Instant),
    #[cfg(feature = "ui")]
    DeviceRead(Instant),
}

/// Why a request a person is waiting on did not complete, separating the
/// daemon's refusals before it did anything, after which the same request may
/// be sent again, from every other failure.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RequestError {
    #[error(transparent)]
    Refused(Refusal),
    #[error("{0}")]
    Failed(String),
}

impl From<ControlError> for RequestError {
    fn from(error: ControlError) -> Self {
        match error.refusal() {
            Some(refusal) => Self::Refused(refusal),
            None => Self::Failed(error.to_string()),
        }
    }
}

/// Why the daemon refused a request before it had any effect. Its sentence
/// is the daemon's own; [`Refusal::cause`] words it for a notice that says
/// what was not done.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum Refusal {
    /// It was busy finishing another operation.
    #[error("{}", crate::terminal_ipc::DAEMON_BUSY)]
    Busy,
    /// Another process held the account list.
    #[error(transparent)]
    AccountList(crate::account::remote::ListHeld),
}

impl Refusal {
    fn from_class(class: crate::terminal_ipc::FailureClass) -> Option<Self> {
        use crate::{
            account::remote::ListHeld,
            terminal_ipc::{Admission, RetryAdvice},
        };
        if class.admission() != Admission::Refused || class.retry_advice() != RetryAdvice::Retry {
            return None;
        }
        match class.reason {
            ProtocolErrorCode::DaemonBusy => Some(Self::Busy),
            ProtocolErrorCode::AccountRegistryBusy => Some(Self::AccountList(ListHeld::Registry)),
            ProtocolErrorCode::AccountLifecycleBusy => Some(Self::AccountList(ListHeld::Lifecycle)),
            _ => None,
        }
    }

    /// What was happening, to begin "‹cause›, so ‹what› was not ‹done›."
    pub fn cause(self) -> &'static str {
        use crate::account::remote::ListHeld;
        match self {
            Self::Busy => "The cagents daemon was busy finishing another operation",
            Self::AccountList(ListHeld::Registry) => "Another window was saving the account list",
            Self::AccountList(ListHeld::Lifecycle) => {
                "Another window was changing accounts, or an agent was starting on one"
            }
        }
    }
}

impl From<String> for RequestError {
    fn from(error: String) -> Self {
        Self::Failed(error)
    }
}

/// Ends a [`ControlClient`]'s connection from another thread.
#[derive(Debug)]
pub struct Hangup(UnixStream);

impl Hangup {
    pub fn hang_up(&self) {
        let _ = self.0.shutdown(std::net::Shutdown::Both);
    }
}

/// Arms an inode watch on a directory that can contain a control socket. The
/// returned descriptor becomes readable when an entry changes.
pub fn watch_control_directory(path: &Path) -> io::Result<impl AsFd> {
    let directory = fs::File::open(path)?;
    crate::fs_watch::FileWatches::shared()
        .and_then(|watches| watches.watch(&directory))
        .ok_or_else(|| io::Error::other("could not watch the control directory"))
}

/// One shared-model edit another client applied, as a watcher receives it.
#[derive(Clone, Debug, PartialEq)]
pub struct ModelEdge {
    /// The registry's sequence after the edit.
    pub sequence: u64,
    pub edit: ModelEdit,
    pub effects: crate::workspace_model::delta::EditEffects,
}

#[cfg(feature = "ui")]
#[derive(Clone, Copy)]
pub enum WindowWatch {
    Inventory,
    Workspace,
}

/// One of the permanent inventory and workspace watches of a window.
#[cfg(feature = "ui")]
pub enum WindowObservation {
    TerminalCreated(Box<TerminalDescriptor>),
    WorkspaceChanged(Box<ModelEdge>),
}

/// Queues observations received before a correlated answer. Once the bound is
/// crossed, the request fails and a replacement takes the complete edges.
#[cfg(feature = "ui")]
#[derive(Default)]
struct ObservationBacklog {
    limit: Option<usize>,
    batch_bytes: usize,
    overflow: bool,
}

#[cfg(feature = "ui")]
impl ObservationBacklog {
    fn push<T>(&mut self, queue: &mut VecDeque<T>, item: T, frame_bytes: usize) {
        if self.overflow {
            return;
        }
        if let Some(limit) = self.limit {
            // Charge the current batch until it drains. This upper bound
            // does not need size bookkeeping alongside individual edges.
            if queue.is_empty() {
                self.batch_bytes = 0;
            }
            self.batch_bytes += frame_bytes;
            self.overflow =
                queue.len() >= limit || self.batch_bytes > 2 * crate::terminal_ipc::MAX_FRAME_BYTES;
        }
        // The edge that trips the bound may carry an irreplaceable removal.
        // The shared request stops immediately on workspace overflow, with
        // at most this one additional decoded edge to pass to its successor.
        queue.push_back(item);
    }

    fn reset<T>(&mut self, queue: &mut VecDeque<T>, limit: usize) {
        queue.clear();
        self.limit = Some(limit);
        self.batch_bytes = 0;
        self.overflow = false;
    }
}

#[cfg(all(test, feature = "ui"))]
#[test]
fn window_observations_keep_the_one_frame_that_crosses_the_byte_budget() {
    let mut backlog = ObservationBacklog::default();
    let mut queued = VecDeque::new();
    backlog.reset(&mut queued, 128);
    for item in [1, 2] {
        backlog.push(&mut queued, item, crate::terminal_ipc::MAX_FRAME_BYTES);
        assert!(!backlog.overflow);
    }
    backlog.push(&mut queued, 3, 1);
    backlog.push(&mut queued, 4, 1);
    assert!(backlog.overflow);
    assert_eq!(queued, [1, 2, 3]);
}

pub struct WorkspaceObservation {
    pub model: WorkspaceModel,
    pub closed: Vec<crate::model::CardId>,
    /// Present for a read-only snapshot, even if there are no labels.
    pub reopening_labels: Option<Vec<(crate::model::AgentId, String)>>,
}

/// The old provider's independently verified queue and the successor result.
pub type PreparedChatResume = (
    Option<crate::chat::ExitedQueue>,
    Result<crate::chat::Session, ProtocolError>,
);

/// A bounded, synchronous client for the current cagents daemon protocol.
pub struct ControlClient {
    device_id: Option<crate::device::DeviceId>,
    stream: UnixStream,
    proof: HostSessionProof,
    /// The envelope version this connection speaks: `PROTOCOL_VERSION`,
    /// except for an update source admitted by `from_stream_at_source_protocol`.
    protocol: u16,
    capabilities: crate::terminal_ipc::capabilities::Capabilities,
    next_request_id: u64,
    /// How many requests this connection has written whole, so a caller can
    /// tell a request that failed before the daemon could have read it.
    requests_written: u64,
    /// Inventory edges that arrived while a correlated response was pending.
    ///
    /// A subscribed connection can be told about a terminal between sending a
    /// request and reading its answer. Buffering keeps the request/response
    /// discipline intact without losing the edge that motivated subscribing.
    observed: VecDeque<TerminalDescriptor>,
    /// Shared-model edges that arrived while a correlated response was pending,
    /// buffered for the same reason `observed` buffers an inventory edge.
    observed_model: VecDeque<ModelEdge>,
    #[cfg(feature = "ui")]
    inventory_backlog: ObservationBacklog,
    #[cfg(feature = "ui")]
    workspace_backlog: ObservationBacklog,
    observed_notifications: VecDeque<crate::notifications::Update>,
    mobile_watch: Option<crate::terminal::ipc::MobileWatch>,
    mobile_changed: bool,
    /// The newest Work board pushed while a correlated response was pending.
    /// Each carries the whole board, so only the newest matters.
    observed_work: Option<(u64, Box<crate::work::Board>)>,
    observed_conversation: Option<(u64, Box<crate::work::ConversationPullRequests>)>,
    /// The newest device reading pushed while a correlated response was
    /// pending; each is complete, so only the newest matters.
    observed_device_stats: Option<(u64, crate::device_stats::DeviceStats)>,
    /// Native chats this connection is attached to, whose change and activity
    /// notifications the daemon interleaves with responses.
    ///
    /// Attaching is only how this client earns the right to close a chat; it
    /// reads nothing from the chat's notifications, so they are dropped.
    attached_chats: BTreeSet<TerminalId>,
    /// Terminal streams this connection successfully requested. Their payloads
    /// are not retained, but queued notifications can outlive a Detach reply,
    /// so remember their IDs for this connection's lifetime.
    terminal_streams: BTreeSet<TerminalId>,
    /// On another device, the capability this connection proved for the
    /// calling session's lineage, used in place of the session's own.
    device_peer: Option<DevicePeer>,
    /// A socket the next request carries in a descriptor frame right after
    /// its own frame: see [`Self::browser_relay`].
    attachment: Option<std::os::fd::OwnedFd>,
}

/// Sends a `SignDeviceChallenge` to this computer's daemon.
type Signer = fn(ClientRequest, Option<Instant>) -> Result<ServerResponse, ControlError>;

fn sign_here(
    request: ClientRequest,
    deadline: Option<Instant>,
) -> Result<ServerResponse, ControlError> {
    let local = crate::terminal::ipc::local_daemon_socket_path().map_err(ControlError::Connect)?;
    let mut client = match deadline {
        Some(deadline) => {
            let handshake = deadline.min(Instant::now() + io_timeout());
            let stream =
                connect_until(&local, handshake, || false).map_err(ControlError::Connect)?;
            ControlClient::from_stream_with_deadline(stream, handshake)?
        }
        None => ControlClient::connect(&local)?,
    };
    client.device_proof_request(request, deadline)
}

/// The capability a connection proved on another device, and what it needs
/// to prove itself again.
struct DevicePeer {
    capability: Authority,
    proved: Instant,
    /// The calling session's own capability, which only this computer's
    /// daemon sees.
    session: Authority,
    device: String,
}

impl std::fmt::Debug for ControlClient {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ControlClient")
            .field("proof", &self.proof)
            .field("protocol", &self.protocol)
            .finish_non_exhaustive()
    }
}

pub fn connect_control_socket(path: &Path, timeout: Duration) -> io::Result<UnixStream> {
    connect_until(path, Instant::now() + timeout, || false)
}

/// How long a window waits for the device to answer one device operation.
pub const DEVICE_OPERATION_DEADLINE: Duration = Duration::from_secs(120);

/// What [`ControlClient::resident_terminals`] reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResidentTerminals {
    pub terminals: Vec<TerminalId>,
    pub transcripts: Vec<PathBuf>,
}

impl ControlClient {
    #[cfg(feature = "test-support")]
    #[doc(hidden)]
    pub fn test_stream(&self) -> &UnixStream {
        &self.stream
    }

    pub fn proof(&self) -> &HostSessionProof {
        &self.proof
    }

    /// Whether this connection negotiated the optional daemon operation.
    pub fn supports(&self, capability: crate::terminal_ipc::capabilities::Capability) -> bool {
        self.capabilities.contains(capability)
    }

    /// The stream and proof of a connection that has asked nothing since its
    /// handshake, for a client that goes on in a protocol of its own, as a
    /// native chat does, without connecting and handshaking again.
    ///
    /// Panics if anything was asked on it: a reply or notification it read
    /// would be lost to the new owner.
    pub fn into_handshaken_stream(self) -> (UnixStream, HostSessionProof) {
        assert_eq!(
            self.next_request_id, 2,
            "the connection has already sent a request"
        );
        let (stream, proof, _) = self.into_unsubscribed_stream();
        (stream, proof)
    }

    /// Hand over a current-protocol connection after ordinary round trips.
    /// The new owner keeps the request sequence, and must subscribe itself.
    #[doc(hidden)]
    pub fn into_unsubscribed_stream(self) -> (UnixStream, HostSessionProof, u64) {
        assert!(
            self.protocol == PROTOCOL_VERSION
                && self.observed.is_empty()
                && self.observed_model.is_empty()
                && self.observed_notifications.is_empty()
                && self.mobile_watch.is_none()
                && self.observed_work.is_none()
                && self.observed_conversation.is_none()
                && self.attached_chats.is_empty()
                && self.terminal_streams.is_empty(),
            "only an unsubscribed current-protocol connection can be handed over"
        );
        (self.stream, self.proof, self.next_request_id)
    }

    /// Whether nothing has arrived on this connection since its last reply,
    /// and the daemon still holds it open. Asks nothing of the daemon and
    /// never blocks.
    ///
    /// A daemon that exits tells each connection it is shutting down before
    /// closing it, and one that crashes just closes it, so neither leaves a
    /// request-only connection quiet. Unsolicited input of any other kind
    /// also ends quiet, so a caller that reconnects whenever a kept
    /// connection isn't quiet never reads a replaced daemon through it.
    pub fn is_quiet(&self) -> bool {
        let mut byte = 0_u8;
        // SAFETY: the descriptor belongs to this live stream, and the one-byte
        // buffer is valid for the call. MSG_PEEK leaves any byte queued.
        let read = unsafe {
            libc::recv(
                self.stream.as_raw_fd(),
                (&mut byte as *mut u8).cast(),
                1,
                libc::MSG_PEEK | libc::MSG_DONTWAIT,
            )
        };
        read < 0 && io::Error::last_os_error().kind() == io::ErrorKind::WouldBlock
    }

    pub(crate) fn protocol(&self) -> u16 {
        self.protocol
    }

    /// Whether the daemon shows a pane or agent in another project's channel
    /// than the one it works in; an older one refuses such a placement.
    pub fn places_across_projects(&self) -> bool {
        self.protocol >= terminal::ipc::CROSS_PROJECT_PANE_MOVES
    }

    /// Release a native-to-terminal replay receipt after its replacement is durable.
    #[cfg(any(
        feature = "ui",
        all(any(test, feature = "test-support"), feature = "host")
    ))]
    pub fn commit_terminal_handoff(&mut self, terminal_id: TerminalId) -> Result<(), ControlError> {
        match self.request_strict(ClientRequest::ChatCommitTerminal { terminal_id })? {
            ServerResponse::Accepted => Ok(()),
            response => Err(unexpected_response(
                "a terminal handoff acknowledgement",
                &response,
            )),
        }
    }

    /// Verify a replacement against an outstanding receipt. This leaves the
    /// receipt available for replay and the separate durable acknowledgement.
    #[cfg(feature = "ui")]
    #[doc(hidden)]
    pub fn verify_chat_terminal_handoff(
        &mut self,
        card: crate::model::CardId,
        source: TerminalId,
        terminal: &crate::model::TerminalSession,
        deadline: Instant,
    ) -> Result<(), ControlError> {
        match self.request_with_deadline(
            ClientRequest::VerifyChatTerminalHandoff {
                card,
                source,
                terminal: terminal.clone(),
            },
            deadline,
        )? {
            ServerResponse::Accepted => Ok(()),
            response => Err(unexpected_response(
                "terminal handoff verification",
                &response,
            )),
        }
    }

    /// Acts for the agent session `authority` was issued to, which may then
    /// change only the terminals it controls. Without a token the connection
    /// keeps acting for the user.
    pub fn authenticate(&mut self, authority: Authority) -> Result<(), ControlError> {
        let reply = self.request_strict(ClientRequest::Authenticate { authority })?;
        Self::expect_authenticated(reply)
    }

    #[cfg(feature = "ui")]
    pub(crate) fn authenticate_for_device_read(
        &mut self,
        authority: Authority,
        deadline: Instant,
    ) -> Result<(), ControlError> {
        let reply = self.request_until(
            ClientRequest::Authenticate { authority },
            None,
            RequestDeadline::DeviceRead(deadline),
        )?;
        Self::expect_authenticated(reply)
    }

    fn expect_authenticated(reply: ServerResponse) -> Result<(), ControlError> {
        match reply {
            ServerResponse::Accepted => Ok(()),
            response => Err(unexpected_response("authentication", &response)),
        }
    }

    /// The terminal inventory, read a page at a time so that no reply has to
    /// hold all of it. A current daemon refuses pages that cross a terminal
    /// ownership change; discard the partial result and retry. Older update
    /// sources may only offer the original unguarded listing.
    pub fn list(&mut self) -> Result<Vec<TerminalDescriptor>, ControlError> {
        self.list_until(Instant::now() + TERMINAL_LIST_TIMEOUT)
    }

    pub fn list_for_terminal_sources(
        &mut self,
        sources: impl IntoIterator<Item = impl std::borrow::Borrow<crate::model::TerminalSession>>,
    ) -> Result<Vec<TerminalDescriptor>, ControlError> {
        let deadline = Instant::now() + TERMINAL_LIST_TIMEOUT;
        let mut inventory = self.list_until(deadline)?;
        self.read_terminal_lineage(&mut inventory, sources, deadline)?;
        Ok(inventory)
    }

    pub fn read_terminal_lineage(
        &mut self,
        inventory: &mut [TerminalDescriptor],
        sources: impl IntoIterator<Item = impl std::borrow::Borrow<crate::model::TerminalSession>>,
        deadline: Instant,
    ) -> Result<(), ControlError> {
        TerminalDescriptor::read_lineage(
            inventory,
            sources,
            |request| self.request_until(request, None, RequestDeadline::TerminalList(deadline)),
            || ControlError::InvalidTerminalLineage,
        )
    }

    fn list_until(&mut self, deadline: Instant) -> Result<Vec<TerminalDescriptor>, ControlError> {
        let deadline = RequestDeadline::TerminalList(deadline);
        if self.protocol() < crate::terminal_ipc::LIST_PAGES_PROTOCOL {
            return match self.request_until(ClientRequest::List, None, deadline)? {
                ServerResponse::Listed { terminals } => Ok(terminals),
                response => Err(unexpected_response("a terminal list", &response)),
            };
        }
        const MAX_RESTARTS: usize = 2;
        let mut restarts = 0;
        let mut inventory: Vec<TerminalDescriptor> = Vec::new();
        loop {
            let after = inventory.last().map(|terminal| terminal.session.id);
            let reply = match self.request_until(ClientRequest::ListPage { after }, None, deadline)
            {
                Err(ControlError::Remote {
                    code: ProtocolErrorCode::NotAdmitted,
                    ref message,
                    retryable: true,
                }) if message == crate::terminal_ipc::TERMINAL_INVENTORY_CHANGED
                    && restarts < MAX_RESTARTS =>
                {
                    restarts += 1;
                    inventory.clear();
                    continue;
                }
                result => result?,
            };
            match reply {
                ServerResponse::ListedPage {
                    terminals,
                    complete,
                } => {
                    // Each page must move past `after`, or the listing would
                    // never end.
                    if !crate::terminal_ipc::page_follows(after, &terminals, complete) {
                        return Err(ControlError::StalledListPage);
                    }
                    inventory.extend(terminals);
                    if complete {
                        return Ok(inventory);
                    }
                }
                response => return Err(unexpected_response("a terminal list", &response)),
            }
        }
    }

    /// Every terminal and conversation the daemon holds or is starting, and
    /// the transcripts they write, read at one instant. A terminal is among
    /// them, with its transcript, from before its transcript writer starts
    /// until it is closed or retired.
    pub fn resident_terminals(&mut self) -> Result<ResidentTerminals, ControlError> {
        match self.request_strict(ClientRequest::ListResidentTerminals)? {
            ServerResponse::ResidentTerminals {
                terminals,
                transcripts,
            } => Ok(ResidentTerminals {
                terminals,
                transcripts,
            }),
            response => Err(unexpected_response("the resident terminals", &response)),
        }
    }

    /// Subscribes this connection to terminals created by other clients.
    ///
    /// Subscribe before listing: an edge that arrives between the two is
    /// buffered rather than lost, while the reverse order would miss a spawn
    /// that happened in the gap.
    pub fn watch_terminals(&mut self) -> Result<(), ControlError> {
        self.watch_terminals_before(None)
    }

    pub fn watch_terminals_before(
        &mut self,
        deadline: Option<Instant>,
    ) -> Result<(), ControlError> {
        match self.request_observation(ClientRequest::WatchTerminals, deadline)? {
            ServerResponse::Accepted => Ok(()),
            response => Err(unexpected_response("inventory observation", &response)),
        }
    }

    /// Blocks until another client creates a terminal.
    ///
    /// An inventory edge has no deadline, so this drops the read timeout
    /// instead of polling: a timeout that expired mid-frame would desynchronize
    /// the stream, and a subscribed connection issues no further requests.
    pub fn next_created_terminal(&mut self) -> Result<TerminalDescriptor, ControlError> {
        if let Some(terminal) = self.observed.pop_front() {
            return Ok(terminal);
        }
        self.stream
            .set_read_timeout(None)
            .map_err(ControlError::Configure)?;
        loop {
            let envelope = self.read_envelope()?;
            self.validate_pinned_envelope(&envelope)?;
            match envelope.message {
                ServerMessage::TerminalCreated { terminal } => return Ok(terminal),
                // The daemon is about to close this connection. Reporting it as
                // a closed connection is what makes an observer reconnect and
                // resynchronize against the successor's inventory.
                ServerMessage::HostShuttingDown => return Err(ControlError::ConnectionClosed),
                ServerMessage::Error(error) => {
                    return Err(ControlError::Remote {
                        code: error.code,
                        message: error.message,
                        retryable: error.retryable,
                    });
                }
                _ => {}
            }
        }
    }

    /// A handle that ends this connection from another thread, so a read
    /// blocked in one of the `next_*` calls returns a closed connection.
    pub fn hangup(&self) -> Result<Hangup, ControlError> {
        self.stream
            .try_clone()
            .map(Hangup)
            .map_err(ControlError::Configure)
    }

    /// Subscribes this connection to the device's load and returns the latest
    /// reading, if one was taken yet, with the revision later readings from
    /// [`Self::next_device_stats`] supersede.
    pub fn watch_device_stats(
        &mut self,
    ) -> Result<(u64, Option<crate::device_stats::DeviceStats>), ControlError> {
        match self.request_strict(ClientRequest::WatchDeviceStats)? {
            ServerResponse::DeviceStats { revision, stats } => Ok((revision, stats)),
            response => Err(unexpected_response("a device load subscription", &response)),
        }
    }

    /// Blocks until the daemon sends a reading newer than `revision`.
    ///
    /// A reading comes only when a figure moves, so this drops the read
    /// timeout rather than polling; a subscribed connection issues no further
    /// requests.
    pub fn next_device_stats(
        &mut self,
        revision: u64,
    ) -> Result<(u64, crate::device_stats::DeviceStats), ControlError> {
        if let Some((observed, stats)) = self.observed_device_stats.take()
            && observed > revision
        {
            return Ok((observed, stats));
        }
        self.next_subscription_event(|message| match message {
            ServerMessage::DeviceStats {
                revision: observed,
                stats,
            } if observed > revision => Some((observed, stats)),
            _ => None,
        })
    }

    /// Takes the newest board that arrived during a correlated request.
    pub fn take_work_board_update(&mut self) -> Option<(u64, Box<crate::work::Board>)> {
        self.observed_work.take()
    }

    /// Takes the newest conversation list that arrived during a correlated request.
    pub fn take_conversation_pull_request_update(
        &mut self,
    ) -> Option<(u64, Box<crate::work::ConversationPullRequests>)> {
        self.observed_conversation.take()
    }

    /// Reads whole frames from a subscribed connection until one event matches.
    /// Call after the subscribe reply, with no correlated request outstanding.
    /// An idle subscription can wait indefinitely. Timing out during a frame
    /// would leave its unread bytes in the stream.
    pub fn next_subscription_event<T>(
        &mut self,
        mut select: impl FnMut(ServerMessage) -> Option<T>,
    ) -> Result<T, ControlError> {
        self.stream
            .set_read_timeout(None)
            .map_err(ControlError::Configure)?;
        loop {
            let envelope = self.read_envelope()?;
            self.validate_pinned_envelope(&envelope)?;
            match envelope.message {
                ServerMessage::HostShuttingDown => return Err(ControlError::ConnectionClosed),
                ServerMessage::Error(error) => {
                    return Err(ControlError::Remote {
                        code: error.code,
                        message: error.message,
                        retryable: error.retryable,
                    });
                }
                message => {
                    if let Some(event) = select(message) {
                        return Ok(event);
                    }
                }
            }
        }
    }

    /// Subscribes to shared-model edges and returns the model in one round trip.
    ///
    /// Unlike `watch_terminals` this needs no separate read: the daemon answers
    /// the subscription with the model itself, so there is no gap between
    /// subscribing and reading for an edit to fall into.
    pub fn watch_workspace_model(&mut self) -> Result<WorkspaceModel, ControlError> {
        self.watch_workspace_state().map(|(model, _)| model)
    }

    /// Subscribe and read the model and closed identities from one snapshot.
    pub fn watch_workspace_state(
        &mut self,
    ) -> Result<(WorkspaceModel, Vec<crate::model::CardId>), ControlError> {
        self.watch_workspace_state_before(None)
    }

    pub fn watch_workspace_state_before(
        &mut self,
        deadline: Option<Instant>,
    ) -> Result<(WorkspaceModel, Vec<crate::model::CardId>), ControlError> {
        match self.request_observation(ClientRequest::WatchWorkspaceModel, deadline)? {
            ServerResponse::WorkspaceSnapshot { model, closed } => Ok((model, closed)),
            response => Err(unexpected_response("a workspace snapshot", &response)),
        }
    }

    /// An ordinary watch keeps the writable baseline available on older daemons.
    /// After a refusal, ask whether the same connection can observe reopening.
    /// Only a daemon that confirms the opt-in accepts the second watch as read-only.
    pub fn watch_workspace_with_reopening(&mut self) -> Result<WorkspaceObservation, ControlError> {
        self.watch_workspace_with_reopening_before(None)
    }

    /// Keeps the whole opt-in handshake within the window observer's budget.
    pub fn watch_workspace_with_reopening_before(
        &mut self,
        deadline: Option<Instant>,
    ) -> Result<WorkspaceObservation, ControlError> {
        match self.watch_workspace_state_before(deadline) {
            Ok((model, closed)) => Ok(WorkspaceObservation {
                model,
                closed,
                reopening_labels: None,
            }),
            Err(
                error @ ControlError::Remote {
                    code: ProtocolErrorCode::Internal,
                    ..
                },
            ) => {
                if !matches!(&error, ControlError::Remote { message, .. }
                    if message == crate::workspace_model::WORKSPACE_WRITER_UNAVAILABLE)
                {
                    return Err(error);
                }
                match self.workspace_registry_identity_before(deadline) {
                    Err(ControlError::Remote {
                        code: ProtocolErrorCode::StoreBusy,
                        message,
                        retryable: true,
                    }) if message == crate::workspace_model::REOPENING_WATCH_AVAILABLE => {}
                    Ok(_) | Err(ControlError::Remote { .. }) => return Err(error),
                    Err(probe_error) => return Err(probe_error),
                }
                let (model, closed) = self.watch_workspace_state_before(deadline)?;
                let (identity, labels) = self.read_agent_labels_before(deadline)?;
                if identity != model.identity {
                    return Err(ControlError::UnexpectedResponse {
                        expected: "agent labels for the observed workspace",
                        actual: "agent labels for a different workspace",
                    });
                }
                Ok(WorkspaceObservation {
                    model,
                    closed,
                    reopening_labels: Some(labels),
                })
            }
            Err(error) => Err(error),
        }
    }

    /// Read the same coherent baseline as a subscription, without a watch.
    pub fn read_workspace_state(
        &mut self,
    ) -> Result<(WorkspaceModel, Vec<crate::model::CardId>), ControlError> {
        self.read_workspace_state_before(None)
    }

    pub fn read_workspace_state_before(
        &mut self,
        deadline: Option<Instant>,
    ) -> Result<(WorkspaceModel, Vec<crate::model::CardId>), ControlError> {
        match self.request_observation(ClientRequest::ReadWorkspaceSnapshot, deadline)? {
            ServerResponse::WorkspaceSnapshot { model, closed } => Ok((model, closed)),
            response => Err(unexpected_response("a workspace snapshot", &response)),
        }
    }

    pub fn workspace_registry_identity(&mut self) -> Result<uuid::Uuid, ControlError> {
        self.workspace_registry_identity_before(None)
    }

    fn workspace_registry_identity_before(
        &mut self,
        deadline: Option<Instant>,
    ) -> Result<uuid::Uuid, ControlError> {
        match self.request_observation(
            ClientRequest::ReadWorkspaceMetadata {
                query: crate::workspace_model::metadata::Query::Identity,
            },
            deadline,
        )? {
            ServerResponse::WorkspaceMetadata(
                crate::workspace_model::metadata::Reply::Identity(identity),
            ) => Ok(identity),
            response => Err(unexpected_response(
                "the workspace registry identity",
                &response,
            )),
        }
    }

    pub fn read_workspace_projects(
        &mut self,
    ) -> Result<(uuid::Uuid, Vec<ModelProject>), ControlError> {
        match self.request_strict(ClientRequest::ReadWorkspaceMetadata {
            query: crate::workspace_model::metadata::Query::Projects,
        })? {
            ServerResponse::WorkspaceMetadata(
                crate::workspace_model::metadata::Reply::Projects { identity, projects },
            ) => Ok((identity, projects)),
            response => Err(unexpected_response("workspace projects", &response)),
        }
    }

    pub fn read_workspace_agents(
        &mut self,
    ) -> Result<(uuid::Uuid, Vec<crate::agent_execution::Agent>), ControlError> {
        match self.request_strict(ClientRequest::ReadWorkspaceMetadata {
            query: crate::workspace_model::metadata::Query::Agents,
        })? {
            ServerResponse::WorkspaceMetadata(
                crate::workspace_model::metadata::Reply::Agents { identity, agents },
            ) => Ok((identity, agents)),
            response => Err(unexpected_response("workspace agents", &response)),
        }
    }

    /// The shared model's identity and sequence, which name exactly one
    /// [`WorkspaceModel`]: a reader holding the model they name need not read
    /// it again. Use the original sequence query when the daemon supports it
    /// by protocol number. Return `None` if the daemon supports neither form.
    pub fn read_workspace_sequence(&mut self) -> Result<Option<(uuid::Uuid, u64)>, ControlError> {
        if let Some(reply) = self.request_named(terminal::ipc::named::WorkspaceSequence)? {
            return Ok(Some((reply.identity, reply.sequence)));
        }
        if !self.supports(terminal::ipc::capabilities::Capability::WorkspaceSequence)
            && self.protocol < terminal::ipc::WORKSPACE_SEQUENCE_PROTOCOL
        {
            return Ok(None);
        }
        match self.request_strict(ClientRequest::ReadWorkspaceMetadata {
            query: crate::workspace_model::metadata::Query::Sequence,
        })? {
            ServerResponse::WorkspaceMetadata(
                crate::workspace_model::metadata::Reply::Sequence { identity, sequence },
            ) => Ok(Some((identity, sequence))),
            response => Err(unexpected_response("the workspace sequence", &response)),
        }
    }

    /// Stable names for managed agents, without loading their conversations.
    pub fn read_agent_labels(
        &mut self,
    ) -> Result<(uuid::Uuid, Vec<(crate::model::AgentId, String)>), ControlError> {
        self.read_agent_labels_before(None)
    }

    pub fn read_agent_labels_before(
        &mut self,
        deadline: Option<Instant>,
    ) -> Result<(uuid::Uuid, Vec<(crate::model::AgentId, String)>), ControlError> {
        match self.request_observation(
            ClientRequest::ReadWorkspaceMetadata {
                query: crate::workspace_model::metadata::Query::AgentLabels,
            },
            deadline,
        )? {
            ServerResponse::WorkspaceMetadata(
                crate::workspace_model::metadata::Reply::AgentLabels { identity, labels },
            ) => Ok((identity, labels)),
            response => Err(unexpected_response("agent labels", &response)),
        }
    }

    /// Lift only a project close that the window had already observed at selection.
    pub fn reopen_observed_project(
        &mut self,
        repository: PathBuf,
        name: String,
        kind: crate::model::ProjectKind,
        observed: crate::workspace_model::ProjectCloseObservation,
    ) -> Result<crate::workspace_model::delta::EditReceipt, ControlError> {
        self.request_named(terminal::ipc::named::ReopenObservedProject {
            repository,
            name,
            kind,
            observed,
        })?
        .map(terminal::ipc::named::ReopenObservedProjectReply::into_receipt)
        .ok_or_else(|| ControlError::Remote {
            code: crate::terminal::ipc::ProtocolErrorCode::InvalidRequest,
            message: "Update cagents before reopening this project.".into(),
            retryable: false,
        })
    }

    /// Commit an edit without reading or transporting unrelated model state.
    pub fn apply_workspace_edit(
        &mut self,
        edit: ModelEdit,
    ) -> Result<crate::workspace_model::delta::EditReceipt, ControlError> {
        if matches!(&edit, ModelEdit::RetireUnnamedChannel { .. })
            && self.protocol() < crate::terminal::ipc::UNNAMED_CHANNEL_RETIREMENT_PROTOCOL
        {
            return Err(ControlError::Remote {
                code: crate::terminal::ipc::ProtocolErrorCode::InvalidRequest,
                message: "Update cagents to retire an unused move destination safely".into(),
                retryable: false,
            });
        }
        match self.request_strict(ClientRequest::ApplyWorkspaceEdit { edit })? {
            ServerResponse::WorkspaceEdit(receipt) => Ok(receipt),
            response => Err(unexpected_response("a workspace edit receipt", &response)),
        }
    }

    pub fn register_mobile_bridge(
        &mut self,
        endpoints: crate::terminal::ipc::MobileBridgeEndpoints,
    ) -> Result<(), ControlError> {
        self.accepted(ClientRequest::RegisterMobileBridge(endpoints))
    }

    pub fn watch_mobile_bridges(&mut self) -> Result<(), ControlError> {
        self.watch_mobile(crate::terminal::ipc::MobileWatch::BridgePresence)
    }

    pub fn next_mobile_bridge_change(&mut self) -> Result<(), ControlError> {
        self.next_mobile_change()
    }

    pub fn mobile_bridges(
        &mut self,
        include_endpoints: bool,
    ) -> Result<(usize, Vec<crate::terminal::ipc::MobileBridgeEndpoints>), ControlError> {
        self.stream
            .set_read_timeout(Some(io_timeout()))
            .map_err(ControlError::Configure)?;
        match self.request_strict(ClientRequest::ReadMobileBridges { include_endpoints })? {
            ServerResponse::MobileBridges { count, endpoints } => Ok((count, endpoints)),
            response => Err(unexpected_response("a mobile bridge snapshot", &response)),
        }
    }

    pub fn watch_mobile(
        &mut self,
        topic: crate::terminal::ipc::MobileWatch,
    ) -> Result<(), ControlError> {
        self.mobile_watch = Some(topic);
        self.accepted(ClientRequest::WatchMobile { topic })
    }

    /// Await the next invalidation. A read can be interrupted by a newer
    /// invalidation; keep that edge for the next pass.
    pub fn next_mobile_change(&mut self) -> Result<(), ControlError> {
        if std::mem::take(&mut self.mobile_changed) {
            return Ok(());
        }
        self.stream
            .set_read_timeout(None)
            .map_err(ControlError::Configure)?;
        let envelope = self.read_envelope()?;
        self.validate_pinned_envelope(&envelope)?;
        match envelope.message {
            ServerMessage::MobileChanged { topic }
                if envelope.request_id.is_none() && Some(topic) == self.mobile_watch =>
            {
                Ok(())
            }
            ServerMessage::HostShuttingDown => Err(ControlError::ConnectionClosed),
            message => Err(ControlError::UnexpectedMessage {
                expected: "a mobile watch update",
                actual: message_name(&message),
            }),
        }
    }

    pub fn mobile_sessions(
        &mut self,
    ) -> Result<Vec<crate::agent_execution::directory::Member>, ControlError> {
        self.stream
            .set_read_timeout(Some(io_timeout()))
            .map_err(ControlError::Configure)?;
        let reply = self.agent(
            Authority::default(),
            crate::agent_execution::Operation::Context {
                scope: crate::agent_execution::directory::Scope::All,
                standing: false,
            },
        )?;
        match reply {
            crate::agent_execution::Reply::Context(context) => Ok(context.sessions.sessions),
            _ => Err(ControlError::UnexpectedResponse {
                expected: "mobile sessions",
                actual: "agent reply",
            }),
        }
    }

    /// Lists sessions and their complete request summaries together, when
    /// the daemon supports both this read and answers by token.
    pub fn mobile_sessions_with_requests(
        &mut self,
    ) -> Result<Option<Vec<crate::agent_execution::directory::Member>>, ControlError> {
        use terminal::ipc::capabilities::Capability;
        if !self.supports(Capability::ChatAnswerPending)
            || !self.supports(Capability::MobileSessions)
        {
            return Ok(None);
        }
        self.stream
            .set_read_timeout(Some(io_timeout()))
            .map_err(ControlError::Configure)?;
        Ok(self
            .request_named(terminal::ipc::named::MobileSessions)?
            .flatten()
            .map(|sessions| sessions.into_iter().map(Into::into).collect()))
    }

    pub fn watch_notifications(
        &mut self,
        presence: crate::notifications::Presence,
    ) -> Result<crate::notifications::Snapshot, ControlError> {
        self.notification_snapshot_request(ClientRequest::WatchNotifications { presence })
    }

    pub fn read_notifications(&mut self) -> Result<crate::notifications::Snapshot, ControlError> {
        self.notification_snapshot_request(ClientRequest::ReadNotifications)
    }

    fn notification_snapshot_request(
        &mut self,
        request: ClientRequest,
    ) -> Result<crate::notifications::Snapshot, ControlError> {
        self.stream
            .set_read_timeout(Some(io_timeout()))
            .map_err(ControlError::Configure)?;
        match self.request_strict(request)? {
            ServerResponse::Notifications { snapshot } => Ok(snapshot),
            response => Err(unexpected_response("agent attention", &response)),
        }
    }

    fn accepted(&mut self, request: ClientRequest) -> Result<(), ControlError> {
        match self.request_strict(request)? {
            ServerResponse::Accepted => Ok(()),
            response => Err(unexpected_response("request acceptance", &response)),
        }
    }

    pub fn observe_review_requests(
        &mut self,
        observed: crate::notifications::review::ObservedRequests,
    ) -> Result<(), ControlError> {
        self.accepted(ClientRequest::ObserveReviewRequests { observed })
    }

    pub fn observe_review_monitor(
        &mut self,
        update: crate::notifications::review::MonitorUpdate,
    ) -> Result<(), ControlError> {
        self.accepted(ClientRequest::ObserveReviewMonitor { update })
    }

    pub fn notification_presence(
        &mut self,
        presence: crate::notifications::Presence,
    ) -> Result<(), ControlError> {
        match self.request_with_deadline(
            ClientRequest::NotificationPresence { presence },
            Instant::now() + NOTIFICATION_PRESENCE_TIMEOUT,
        )? {
            ServerResponse::Accepted => Ok(()),
            response => Err(unexpected_response("request acceptance", &response)),
        }
    }

    pub fn notification_preferences(
        &mut self,
        preferences: Option<crate::notifications::Preferences>,
    ) -> Result<(), ControlError> {
        self.accepted(ClientRequest::NotificationPreferencesChanged { preferences })
    }

    /// Asks the daemon to show a test notification and waits for the
    /// desktop's answer.
    pub fn send_test_notification(
        &mut self,
    ) -> Result<crate::notifications::TestOutcome, ControlError> {
        match self.request_with_deadline(
            ClientRequest::SendTestNotification,
            Instant::now() + crate::notifications::TEST_TIMEOUT + io_timeout(),
        )? {
            ServerResponse::NotificationTest { outcome } => Ok(outcome),
            response => Err(unexpected_response(
                "a test notification outcome",
                &response,
            )),
        }
    }

    pub fn send_test_mobile_notification(
        &mut self,
    ) -> Result<crate::notifications::TestOutcome, ControlError> {
        match self.request_with_deadline(
            ClientRequest::SendTestMobileNotification,
            Instant::now() + crate::notifications::TEST_TIMEOUT + io_timeout(),
        )? {
            ServerResponse::NotificationTest { outcome } => Ok(outcome),
            response => Err(unexpected_response(
                "a mobile test notification outcome",
                &response,
            )),
        }
    }

    /// The person's answer to the pending request `token` names, without
    /// attaching to its conversation; see
    /// [`terminal::ipc::named::ChatAnswerPending`]. A daemon that didn't
    /// negotiate it refuses with `InvalidRequest`; check
    /// [`Self::answers_pending`] first. A failure before the daemon could
    /// have read the answer is [`ControlError::NotSent`]: it was not given.
    pub fn answer_pending(
        &mut self,
        chat_id: crate::model::TerminalId,
        token: String,
        action: String,
        answers: Vec<crate::chat::Answer>,
        expires_at_ms: u64,
    ) -> Result<(), ControlError> {
        // The daemon replies once the session confirms the answer, which it
        // takes until `expires_at_ms`, or once its confirmation wait ends.
        let waits = Duration::from_millis(
            expires_at_ms.saturating_sub(crate::chat::now_ms().unwrap_or(expires_at_ms)),
        )
        .saturating_add(ANSWER_CONFIRMATION);
        let written = self.requests_written;
        // Whether the answer may have been given depends on whether the
        // daemon could have read it.
        let unsent = |client: &Self, error: ControlError| {
            if client.requests_written == written {
                ControlError::NotSent(Box::new(error))
            } else {
                error
            }
        };
        if let Err(error) = self.stream.set_read_timeout(Some(waits)) {
            return Err(unsent(self, ControlError::Configure(error)));
        }
        let request = terminal::ipc::named::ChatAnswerPending {
            authority: crate::agent_execution::Authority::from_environment(),
            chat_id: chat_id.as_uuid(),
            token,
            action,
            answers: answers.into_iter().map(Into::into).collect(),
            expires_at_ms,
        };
        match self
            .request_named(request)
            .map_err(|error| unsent(self, error))?
        {
            Some(terminal::ipc::named::ChatAnswerPendingReply) => Ok(()),
            None => Err(ControlError::Remote {
                code: ProtocolErrorCode::InvalidRequest,
                message: "This computer's cagents daemon can't take an answer outside its conversation; update it".into(),
                retryable: false,
            }),
        }
    }

    /// Whether this daemon takes [`Self::answer_pending`] and tells which
    /// requests it takes them for, with either session read.
    pub fn answers_pending(&self) -> bool {
        use terminal::ipc::capabilities::Capability;
        self.supports(Capability::ChatAnswerPending)
            && (self.supports(Capability::MobileSessions)
                || self.supports(Capability::ChatPendingRequests))
    }

    /// Each waiting session's first pending request, whole, as
    /// [`terminal::ipc::named::ChatPendingRequests`] reads it; `None` from a
    /// daemon that didn't negotiate it.
    pub fn pending_requests(
        &mut self,
    ) -> Result<Option<Vec<(crate::model::TerminalId, crate::chat::RequestSummary)>>, ControlError>
    {
        self.stream
            .set_read_timeout(Some(io_timeout()))
            .map_err(ControlError::Configure)?;
        let request = terminal::ipc::named::ChatPendingRequests {
            authority: crate::agent_execution::Authority::default(),
        };
        Ok(self.request_named(request)?.map(|reply| {
            reply
                .requests
                .into_iter()
                .map(terminal::ipc::named::PendingRequestLine::into_summary)
                .collect()
        }))
    }

    /// Tells the daemon that this connection serves the paired phone
    /// `phone`, and whether it watches its notices; see
    /// [`terminal::ipc::named::PhoneWatching`]. `false` from a daemon that
    /// didn't negotiate it, which wakes the phone regardless.
    pub fn report_phone_watching(
        &mut self,
        phone: &str,
        watching: bool,
    ) -> Result<bool, ControlError> {
        self.stream
            .set_read_timeout(Some(io_timeout()))
            .map_err(ControlError::Configure)?;
        let request = terminal::ipc::named::PhoneWatching {
            phone: phone.to_owned(),
            watching,
        };
        Ok(self.request_named(request)?.is_some())
    }

    pub fn acknowledge_notification(&mut self, id: uuid::Uuid) -> Result<(), ControlError> {
        self.accepted(ClientRequest::AcknowledgeNotification { id })
    }

    pub fn next_notification(&mut self) -> Result<crate::notifications::Update, ControlError> {
        if let Some(update) = self.observed_notifications.pop_front() {
            return Ok(update);
        }
        self.stream
            .set_read_timeout(None)
            .map_err(ControlError::Configure)?;
        loop {
            let envelope = self.read_envelope()?;
            self.validate_pinned_envelope(&envelope)?;
            match envelope.message {
                ServerMessage::NotificationsChanged => {
                    return Ok(crate::notifications::Update::Changed);
                }
                ServerMessage::NotificationActivated { target } => {
                    return Ok(crate::notifications::Update::Activated(target));
                }
                ServerMessage::AutomationProposalsChanged { repository } => {
                    return Ok(crate::notifications::Update::AutomationProposalsChanged(
                        repository,
                    ));
                }
                ServerMessage::AutomationsChanged => {
                    return Ok(crate::notifications::Update::AutomationsChanged);
                }
                ServerMessage::CommandsChanged => {
                    return Ok(crate::notifications::Update::CommandsChanged);
                }
                ServerMessage::CommandProposalsChanged => {
                    return Ok(crate::notifications::Update::CommandProposalsChanged);
                }
                ServerMessage::CommandRunConfirmation { run } => {
                    return Ok(crate::notifications::Update::CommandRunConfirmation(run));
                }
                ServerMessage::HostShuttingDown => return Err(ControlError::ConnectionClosed),
                ServerMessage::Error(error) => {
                    return Err(ControlError::Remote {
                        code: error.code,
                        message: error.message,
                        retryable: error.retryable,
                    });
                }
                _ => {}
            }
        }
    }

    /// Reads the shared model without subscribing, for a client whose state
    /// machine has no place for an unsolicited frame.
    pub fn read_workspace_model(&mut self) -> Result<WorkspaceModel, ControlError> {
        self.expect_model(ClientRequest::ReadWorkspaceModel)
    }

    /// Reads one scope of the shared model: its view, `None` when the registry
    /// has no such scope, and the model sequence it is consistent with.
    pub fn read_workspace_view(
        &mut self,
        scope: crate::workspace_model::views::Scope,
    ) -> Result<(Option<crate::workspace_model::views::View>, u64), ControlError> {
        self.read_workspace_view_before(scope, None)
    }

    pub fn read_workspace_view_before(
        &mut self,
        scope: crate::workspace_model::views::Scope,
        deadline: Option<Instant>,
    ) -> Result<(Option<crate::workspace_model::views::View>, u64), ControlError> {
        self.restore_read_timeout()?;
        match self.request_observation(ClientRequest::ReadWorkspaceView { scope }, deadline)? {
            ServerResponse::WorkspaceView { view, sequence } => Ok((view, sequence)),
            response => Err(unexpected_response("a workspace view", &response)),
        }
    }

    /// Moves a pane into a channel of any open project, or into a new one
    /// made for it; `pane: None` is the authenticated agent session's own
    /// pane. A pane moved to another project keeps working where it did.
    pub fn move_pane(
        &mut self,
        pane: Option<crate::model::CardId>,
        destination: crate::workspace_model::PaneDestination,
    ) -> Result<crate::workspace_model::PaneMove, ControlError> {
        if matches!(
            destination,
            crate::workspace_model::PaneDestination::NewChannelInProject { .. }
        ) && self.protocol() < terminal::ipc::CROSS_PROJECT_PANE_MOVES
        {
            return Err(ControlError::UnsupportedVersion {
                actual: self.protocol(),
            });
        }
        match self.request_strict(ClientRequest::MovePane {
            pane,
            destination,
            operation: uuid::Uuid::new_v4(),
        })? {
            ServerResponse::PaneMoved(moved) => Ok(moved),
            response => Err(unexpected_response("a moved pane", &response)),
        }
    }

    /// Names a pane or channel, or with an empty `name` removes the name
    /// this caller gave it: the person's from a person's shell, the agent's
    /// from an agent session, which shows only while the person has given
    /// none.
    pub fn rename(
        &mut self,
        target: crate::workspace_model::RenameTarget,
        name: String,
    ) -> Result<crate::workspace_model::Renamed, ControlError> {
        if self.protocol() < terminal::ipc::AGENT_NAMES {
            return Err(ControlError::UnsupportedVersion {
                actual: self.protocol(),
            });
        }
        match self.request_strict(ClientRequest::Rename { target, name })? {
            ServerResponse::Renamed(renamed) => Ok(renamed),
            response => Err(unexpected_response("a renamed pane or channel", &response)),
        }
    }

    /// Opens, lists, closes or hands over an agent's browser pane: see
    /// [`crate::browser_agent`].
    pub fn browser(
        &mut self,
        request: crate::browser_agent::Request,
    ) -> Result<crate::browser_agent::Reply, ControlError> {
        match self.request_strict(ClientRequest::Browser(request))? {
            ServerResponse::Browser(reply) => Ok(reply),
            response => Err(unexpected_response("a browser pane", &response)),
        }
    }

    /// Hands the daemon `socket`, the window's end of the link its browser
    /// host's DevTools pipe is relayed over: see
    /// [`crate::browser_agent::devtools`].
    pub fn browser_relay(&mut self, socket: std::os::fd::OwnedFd) -> Result<(), ControlError> {
        self.attachment = Some(socket);
        let reply = self.browser(crate::browser_agent::Request::Relay);
        self.attachment = None;
        match reply? {
            crate::browser_agent::Reply::Relaying => Ok(()),
            _ => Err(ControlError::UnexpectedResponse {
                expected: "the browser relay",
                actual: "another browser reply",
            }),
        }
    }

    /// Applies one edit and returns the resulting model, which is how the
    /// client that minted a channel learns the rank the registry gave it.
    pub fn edit_workspace_model(
        &mut self,
        edit: ModelEdit,
    ) -> Result<WorkspaceModel, ControlError> {
        self.expect_model(ClientRequest::EditWorkspaceModel { edit })
    }

    /// Blocks until another client edits the shared model.
    ///
    /// A model edge has no deadline, so this drops the read timeout rather than
    /// polling: a timeout expiring mid-frame would desynchronize the stream, and
    /// a subscribed connection issues no further requests.
    pub fn next_workspace_model_edit(&mut self) -> Result<ModelEdge, ControlError> {
        if let Some(edge) = self.observed_model.pop_front() {
            return Ok(edge);
        }
        self.stream
            .set_read_timeout(None)
            .map_err(ControlError::Configure)?;
        loop {
            let envelope = self.read_envelope()?;
            self.validate_pinned_envelope(&envelope)?;
            match envelope.message {
                ServerMessage::WorkspaceModelEdited {
                    sequence,
                    edit,
                    effects,
                } => {
                    return Ok(ModelEdge {
                        sequence,
                        edit,
                        effects,
                    });
                }
                // The daemon is about to close this connection. Reporting it as
                // a closed connection is what makes a watcher reconnect and
                // resynchronize against the successor's registry.
                ServerMessage::HostShuttingDown => return Err(ControlError::ConnectionClosed),
                ServerMessage::Error(error) => {
                    return Err(ControlError::Remote {
                        code: error.code,
                        message: error.message,
                        retryable: error.retryable,
                    });
                }
                _ => {}
            }
        }
    }

    /// Take complete workspace frames already received before abandoning the
    /// stream. The observer can apply them on its replacement with the same
    /// daemon proof, including lifecycle effects a fresh snapshot omits.
    #[cfg(feature = "ui")]
    pub fn take_window_workspace_edges(&mut self) -> VecDeque<ModelEdge> {
        std::mem::take(&mut self.observed_model)
    }

    /// Drain complete terminal creation frames before abandoning this stream.
    #[cfg(feature = "ui")]
    pub fn take_window_terminal_creations(&mut self) -> VecDeque<TerminalDescriptor> {
        std::mem::take(&mut self.observed)
    }

    /// Give a shared observation connection a shorter inventory budget. A
    /// dedicated inventory connection uses the normal list budget.
    #[cfg(feature = "ui")]
    pub fn list_for_window_watch(
        &mut self,
        deadline: Instant,
    ) -> Result<Vec<TerminalDescriptor>, ControlError> {
        self.list_until(deadline)
    }

    /// Bound the topic's pending edges while a correlated reply is in flight.
    /// A new baseline replaces edges that were decoded before its request.
    #[cfg(feature = "ui")]
    pub fn prepare_window_watch(&mut self, topic: WindowWatch, limit: usize) {
        match topic {
            WindowWatch::Inventory => self.inventory_backlog.reset(&mut self.observed, limit),
            WindowWatch::Workspace => self
                .workspace_backlog
                .reset(&mut self.observed_model, limit),
        }
    }

    /// Wait for either window observation, including edges that interrupted a
    /// correlated reply. An idle timeout happens before reading any frame, so
    /// the caller can retry a refused watch or check whether the window closed.
    #[cfg(feature = "ui")]
    pub fn next_window_observation(
        &mut self,
        until: Instant,
    ) -> Result<Option<WindowObservation>, ControlError> {
        loop {
            if let Some(terminal) = self.observed.pop_front() {
                return Ok(Some(WindowObservation::TerminalCreated(Box::new(terminal))));
            }
            if let Some(edge) = self.observed_model.pop_front() {
                return Ok(Some(WindowObservation::WorkspaceChanged(Box::new(edge))));
            }
            if !crate::descriptor::wait_for_activity(self.stream.as_fd(), libc::POLLIN, Some(until))
                .map_err(ControlError::Configure)?
            {
                return Ok(None);
            }

            // Once a frame starts, finish reading it under the normal I/O
            // budget. Abandoning a partial frame means abandoning the socket.
            let timeout = io_timeout();
            let envelope =
                self.read_requested_envelope(Some(Instant::now() + timeout), Some(timeout));
            self.restore_read_timeout()?;
            let (envelope, frame_bytes) = envelope?;
            self.validate_pinned_envelope(&envelope)?;
            if envelope.request_id.is_some() {
                return Err(ControlError::UnexpectedMessage {
                    expected: "a window observation",
                    actual: message_name(&envelope.message),
                });
            }
            match self.absorb_counted(envelope.message, frame_bytes) {
                None => {}
                Some(ServerMessage::HostShuttingDown) => {
                    return Err(ControlError::ConnectionClosed);
                }
                Some(ServerMessage::Error(error)) => {
                    return Err(ControlError::ConnectionRejected {
                        code: error.code,
                        message: error.message,
                        retryable: error.retryable,
                    });
                }
                Some(message) => {
                    return Err(ControlError::UnexpectedMessage {
                        expected: "a window observation",
                        actual: message_name(&message),
                    });
                }
            }
        }
    }

    fn expect_model(&mut self, request: ClientRequest) -> Result<WorkspaceModel, ControlError> {
        match self.request_strict(request)? {
            ServerResponse::WorkspaceModel { model } => Ok(model),
            response => Err(unexpected_response("the shared workspace model", &response)),
        }
    }

    pub fn list_chats(&mut self) -> Result<Vec<crate::chat::Session>, ControlError> {
        let deadline = Instant::now() + Duration::from_secs(30);
        crate::terminal_ipc::ChatInventoryPage::collect(
            |request| {
                self.request_with_deadline(request, deadline.min(Instant::now() + io_timeout()))
            },
            |message| ControlError::Configure(io::Error::other(message)),
        )
    }

    /// Keep one attachment while an updater observes an already listed owner.
    /// Old source protocols expose parent-turn state only in their resident
    /// snapshot. Attach once, then read only publications newer than the last
    /// observed generation; repeatedly attaching could recover history.
    pub(crate) fn observe_update_chat(
        &mut self,
        session: crate::chat::Session,
    ) -> Result<crate::chat::Snapshot, ControlError> {
        self.observe_update_chat_until(session, Instant::now() + io_timeout())
    }

    pub(crate) fn observe_update_chat_until(
        &mut self,
        session: crate::chat::Session,
        deadline: Instant,
    ) -> Result<crate::chat::Snapshot, ControlError> {
        let id = session.id;
        self.attached_chats.insert(id);
        let snapshot = match self.request_with_deadline(
            ClientRequest::ChatAttach {
                session: session.clone(),
            },
            deadline,
        )? {
            ServerResponse::ChatAttached {
                session: attached,
                snapshot,
            } if attached == session => snapshot,
            response => return Err(unexpected_response("the observed chat's owner", &response)),
        };
        match self.request_with_deadline(
            ClientRequest::ChatVisibility {
                chat_id: id,
                visible: true,
            },
            deadline,
        )? {
            ServerResponse::Accepted => Ok(snapshot),
            response => Err(unexpected_response("chat observation admission", &response)),
        }
    }

    pub(crate) fn read_update_chat(
        &mut self,
        chat_id: TerminalId,
        generation: u64,
    ) -> Result<Option<crate::chat::Snapshot>, ControlError> {
        self.read_update_chat_until(chat_id, generation, Instant::now() + io_timeout())
    }

    pub(crate) fn read_update_chat_until(
        &mut self,
        chat_id: TerminalId,
        generation: u64,
        deadline: Instant,
    ) -> Result<Option<crate::chat::Snapshot>, ControlError> {
        match self.request_with_deadline(
            ClientRequest::ChatRead {
                chat_id,
                after_generation: Some(generation),
            },
            deadline,
        )? {
            ServerResponse::ChatSnapshot {
                chat_id: actual,
                snapshot,
            } if actual == chat_id => Ok(snapshot),
            ServerResponse::ChatUpdate {
                chat_id: actual,
                update,
            } if actual == chat_id
                && update.base_generation == generation
                && update.metadata.generation > generation =>
            {
                // A presentation delta carries complete current metadata for
                // the parent and children. The update wait needs no transcript
                // reconstruction, but must still enforce the delta's base.
                Ok(Some(update.metadata))
            }
            response => Err(unexpected_response(
                "the observed chat's publication",
                &response,
            )),
        }
    }

    /// The update-only source boundary uses only these qualified, non-launching
    /// operations. Every request shares its caller's absolute quiescence budget.
    pub(crate) fn update_quiescence_request(
        &mut self,
        request: ClientRequest,
        deadline: Instant,
    ) -> Result<ServerResponse, ControlError> {
        if !matches!(
            &request,
            ClientRequest::ChatList
                | ClientRequest::ChatListPage { .. }
                | ClientRequest::UpgradeImpact { .. }
                | ClientRequest::ChatCommand {
                    command: crate::chat::Command::Interrupt
                        | crate::chat::Command::StopSubagent { .. },
                    ..
                }
                | ClientRequest::Agent {
                    operation: crate::agent_execution::Operation::Directory(
                        crate::agent_execution::directory::Scope::All
                    ),
                    ..
                }
                | ClientRequest::Agent {
                    operation: crate::agent_execution::Operation::Control {
                        command: crate::agent_execution::Control::Interrupt {
                            including_subagents: false
                        },
                        ..
                    },
                    ..
                }
                | ClientRequest::Agent {
                    operation: crate::agent_execution::Operation::SuspendForUpdate { .. },
                    ..
                }
        ) {
            return Err(ControlError::Configure(io::Error::other(
                "Unqualified update quiescence operation",
            )));
        }
        self.request_with_deadline(request, deadline)
    }

    /// Capture a listed chat's transcript immediately before acting on it.
    /// This can recover source history, so it must never be used for polling.
    pub(crate) fn capture_chat_snapshot(
        &mut self,
        session: crate::chat::Session,
    ) -> Result<crate::chat::Snapshot, ControlError> {
        let id = session.id;
        self.attached_chats.insert(id);
        let result = match self.request_strict(ClientRequest::ChatAttach {
            session: session.clone(),
        }) {
            Ok(ServerResponse::ChatAttached {
                session: attached,
                snapshot,
            }) if attached == session => Ok(snapshot),
            Ok(response) => Err(unexpected_response(
                "the reviewed chat's history",
                &response,
            )),
            Err(error @ ControlError::Remote { .. }) => {
                self.attached_chats.remove(&id);
                return Err(error);
            }
            Err(error) => return Err(error),
        };
        let detached = self.request_strict(ClientRequest::ChatDetach { chat_id: id });
        if matches!(detached, Ok(ServerResponse::Detached)) {
            self.attached_chats.remove(&id);
        }
        match detached {
            Ok(ServerResponse::Detached) => result,
            Ok(response) => Err(unexpected_response("chat history detachment", &response)),
            Err(error) => Err(error),
        }
    }

    /// Closes a native chat this client did not open.
    ///
    /// The daemon honours a close only from an attached client, so this
    /// attaches first with the session as the inventory reported it. Closing
    /// interrupts the provider's work and frees the conversation; it is what
    /// worktree deletion does to the chats still running inside the directory.
    /// Its response deadline covers the provider's interruption and process
    /// termination grace periods; success still requires confirmed teardown.
    ///
    /// Attached, this connection is sent the chat's notifications until the
    /// close removes it - the interrupt the close delivers is itself reported
    /// as activity - so they are expected between the requests' responses.
    pub fn close_chat(&mut self, session: crate::chat::Session) -> Result<(), ControlError> {
        self.close_attached_chat(session, |_| true)
            .map(|_| ())
            .map_err(|failure| failure.error)
    }

    /// The updater keeps the source's final transcript page after its own
    /// confirmed teardown, including output produced during interruption.
    pub fn close_chat_with_snapshot(
        &mut self,
        session: crate::chat::Session,
    ) -> Result<crate::chat::Snapshot, ControlError> {
        self.close_chat_with_snapshot_tracked(session)
            .map_err(|failure| failure.error)
    }

    pub(crate) fn close_chat_with_snapshot_tracked(
        &mut self,
        session: crate::chat::Session,
    ) -> Result<crate::chat::Snapshot, ChatCloseError<ControlError>> {
        let reviewed = session.clone();
        self.close_attached_chat(session, |attached| attached == &reviewed)
    }

    fn close_attached_chat(
        &mut self,
        session: crate::chat::Session,
        accepts_attachment: impl Fn(&crate::chat::Session) -> bool,
    ) -> Result<crate::chat::Snapshot, ChatCloseError<ControlError>> {
        let chat_id = session.id;
        // The daemon subscribes this connection before it answers the
        // attachment, so the chat's notifications can arrive ahead of that
        // answer.
        self.attached_chats.insert(chat_id);
        let (closed, sent) = match self.request_strict(ClientRequest::ChatAttach { session }) {
            Ok(ServerResponse::ChatAttached {
                session: attached, ..
            }) if accepts_attachment(&attached) => {
                let written = self.requests_written;
                let closed = self
                    .request_with_deadline(
                        ClientRequest::ChatClose { chat_id },
                        Instant::now() + CHAT_CLOSE_TIMEOUT,
                    )
                    .and_then(|response| match response {
                        ServerResponse::ChatClosed { snapshot, .. } => Ok(snapshot),
                        response => Err(unexpected_response("a native chat close", &response)),
                    });
                (closed, self.requests_written != written)
            }
            Ok(response) => (
                Err(unexpected_response("a native chat attachment", &response)),
                false,
            ),
            // The daemon refuses an attachment before it subscribes anyone.
            Err(error @ ControlError::Remote { .. }) => {
                self.attached_chats.remove(&chat_id);
                return Err(ChatCloseError::not_sent(error));
            }
            Err(error) => return Err(ChatCloseError::not_sent(error)),
        };
        let detached = match &closed {
            // The daemon removed the chat, and every notification about it,
            // before answering.
            Ok(_) => true,
            // The daemon answered, so the connection is still in step and can
            // stop the notifications of a chat it did not close.
            Err(ControlError::Remote { .. } | ControlError::UnexpectedResponse { .. }) => matches!(
                self.request_strict(ClientRequest::ChatDetach { chat_id }),
                Ok(ServerResponse::Detached)
            ),
            Err(_) => false,
        };
        if detached {
            self.attached_chats.remove(&chat_id);
        }
        closed.map_err(|error| ChatCloseError { error, sent })
    }

    pub fn begin_chat_close(
        &mut self,
        receipt: uuid::Uuid,
        session: crate::chat::Session,
    ) -> Result<(), ControlError> {
        match self.request_strict(ClientRequest::BeginChatClose { receipt, session })? {
            ServerResponse::Accepted => Ok(()),
            response => Err(unexpected_response("acceptance of a chat close", &response)),
        }
    }

    pub fn read_chat_close(
        &mut self,
        receipt: uuid::Uuid,
    ) -> Result<crate::terminal_ipc::ChatCloseOutcome, ControlError> {
        match self.request_strict(ClientRequest::ReadChatClose { receipt })? {
            ServerResponse::ChatCloseOutcome(outcome) => Ok(outcome),
            response => Err(unexpected_response("a chat close outcome", &response)),
        }
    }

    pub fn acknowledge_chat_close(&mut self, receipt: uuid::Uuid) -> Result<(), ControlError> {
        match self.request_strict(ClientRequest::AcknowledgeChatClose { receipt })? {
            ServerResponse::Accepted => Ok(()),
            response => Err(unexpected_response(
                "acknowledgement of a chat close outcome",
                &response,
            )),
        }
    }

    /// Proves teardown without reopening provider history or creating an actor.
    pub fn close_retained_chat(
        &mut self,
        session: crate::chat::Session,
    ) -> Result<(), ControlError> {
        match self.request_with_deadline(
            ClientRequest::ChatCloseRetained { session },
            Instant::now() + RETAINED_CHAT_CLOSE_TIMEOUT,
        )? {
            ServerResponse::Accepted => Ok(()),
            response => Err(unexpected_response(
                "retained native owner teardown",
                &response,
            )),
        }
    }

    /// What still runs for a conversation whose Cagents helper died, after
    /// ending those of `end` proved to be the conversation's; see
    /// [`ClientRequest::ChatLostProcesses`].
    pub fn lost_chat_processes(
        &mut self,
        session: crate::chat::Session,
        end: Vec<crate::terminal::ipc::ProcessStart>,
    ) -> Result<Vec<crate::terminal::ipc::LostProcess>, ControlError> {
        match self.request_with_deadline(
            ClientRequest::ChatLostProcesses { session, end },
            Instant::now() + LOST_PROCESSES_TIMEOUT,
        )? {
            ServerResponse::ChatLostProcesses { processes } => Ok(processes),
            response => Err(unexpected_response(
                "a lost conversation's processes",
                &response,
            )),
        }
    }

    pub fn prepare_chat_resume(
        &mut self,
        source: crate::chat::Session,
    ) -> Result<crate::chat::Session, ControlError> {
        match self.request_strict(ClientRequest::ChatPrepareResume { source })? {
            ServerResponse::ChatResumePrepared { session } => Ok(session),
            response => Err(unexpected_response(
                "a prepared conversation resume",
                &response,
            )),
        }
    }

    /// Prepare an exact successor while preserving the old provider's
    /// verified final queue, even when later preparation is refused.
    pub fn prepare_chat_resume_with_queue(
        &mut self,
        source: crate::chat::Session,
    ) -> Result<PreparedChatResume, ControlError> {
        let expected = source.id;
        match self.request_strict(ClientRequest::ChatPrepareResumeWithQueue { source })? {
            ServerResponse::ChatResumePreparedWithQueue {
                source,
                queued,
                prepared,
            } if source == expected => {
                let queued = queued
                    .map(|first| {
                        crate::terminal_ipc::collect_exited_queue(
                            source,
                            first,
                            |request| self.request_strict(request),
                            || ControlError::InvalidExitedQueuePage,
                        )
                    })
                    .transpose()?;
                Ok((queued, prepared))
            }
            response => Err(unexpected_response(
                "a prepared conversation resume with its exact final queue",
                &response,
            )),
        }
    }

    /// Record Start a new conversation in an unpublished pane that shows the
    /// stopped `source`, and return the ID of the draft that replaces it.
    pub fn replace_local_chat_draft(
        &mut self,
        registry: uuid::Uuid,
        card: crate::model::CardId,
        source: crate::chat::Session,
    ) -> Result<TerminalId, ControlError> {
        match self.request_strict(ClientRequest::ChatReplaceLocalDraft {
            registry,
            card,
            source,
        })? {
            ServerResponse::ChatLocalDraftReplaced(draft) => Ok(draft),
            response => Err(unexpected_response("the replacement chat draft", &response)),
        }
    }

    /// A completed native actor's exact held input, without preparing or
    /// launching a successor. An unavailable receipt is distinct from empty.
    pub fn read_exited_chat_queue(
        &mut self,
        source: crate::chat::Session,
    ) -> Result<Option<crate::chat::ExitedQueue>, ControlError> {
        self.read_exited_chat_queue_bounded(source, None)
    }

    pub(crate) fn read_exited_chat_queue_bounded(
        &mut self,
        source: crate::chat::Session,
        max_bytes: Option<usize>,
    ) -> Result<Option<crate::chat::ExitedQueue>, ControlError> {
        let expected = source.id;
        self.read_queue_receipt(
            expected,
            ClientRequest::ChatReadExitedQueue {
                source,
                execution: None,
            },
            max_bytes,
        )
    }

    pub(crate) fn read_retired_queue_attestation_bounded(
        &mut self,
        source: crate::chat::Session,
        max_bytes: usize,
    ) -> Result<Option<crate::chat::ExitedQueue>, ControlError> {
        self.read_queue_receipt(
            source.id,
            ClientRequest::ChatReadRetiredQueueAttestation { source },
            Some(max_bytes),
        )
    }

    fn read_queue_receipt(
        &mut self,
        expected: TerminalId,
        request: ClientRequest,
        max_bytes: Option<usize>,
    ) -> Result<Option<crate::chat::ExitedQueue>, ControlError> {
        match self.request_strict(request)? {
            ServerResponse::ChatExitedQueue { source, queued } if source == expected => queued
                .filter(|first| max_bytes.is_none_or(|limit| first.total as usize <= limit))
                .map(|first| {
                    crate::terminal_ipc::collect_exited_queue(
                        source,
                        first,
                        |request| self.request_strict(request),
                        || ControlError::InvalidExitedQueuePage,
                    )
                })
                .transpose(),
            response => Err(unexpected_response(
                "a completed chat's exact queue",
                &response,
            )),
        }
    }

    /// Release a completed queue after the exact input and its replay
    /// checkpoint have been saved together.
    pub fn commit_exited_chat_queue(
        &mut self,
        source: crate::chat::Session,
        queue_ids: Vec<String>,
    ) -> Result<(), ControlError> {
        match self.request_strict(ClientRequest::ChatCommitExitedQueue { source, queue_ids })? {
            ServerResponse::Accepted => Ok(()),
            response => Err(unexpected_response(
                "an exited queue acknowledgement",
                &response,
            )),
        }
    }

    /// The exact recipient's captured provider account, resolved by the
    /// daemon hosting it rather than the machine running the window.
    pub fn chat_queue_recipient_scope(
        &mut self,
        session: crate::chat::Session,
    ) -> Result<Option<[u8; 32]>, ControlError> {
        let expected = session.id;
        match self.request_strict(ClientRequest::ChatQueueRecipientScope { session })? {
            ServerResponse::ChatQueueRecipientScope {
                source,
                account_scope,
            } if source == expected => Ok(account_scope),
            response => Err(unexpected_response(
                "a chat's captured queue scope",
                &response,
            )),
        }
    }

    pub fn resolve_existing_chat(
        &mut self,
        source: crate::chat::Session,
    ) -> Result<Option<crate::chat::Session>, ControlError> {
        self.request_named(terminal::ipc::named::ResolveExistingChat { source })
    }

    pub fn reserve_terminal_ids(&mut self) -> Result<Vec<TerminalId>, ControlError> {
        match self.request_strict(ClientRequest::ReserveTerminalIds)? {
            ServerResponse::TerminalIdsReserved(ids)
                if ids.len() == crate::terminal_ipc::TERMINAL_ID_BATCH_SIZE
                    && ids.iter().all(|id| !id.as_uuid().is_nil())
                    && ids.iter().collect::<std::collections::BTreeSet<_>>().len() == ids.len() =>
            {
                Ok(ids)
            }
            response => Err(unexpected_response("a terminal ID batch", &response)),
        }
    }

    pub fn spawn(
        &mut self,
        session: TerminalSession,
        options: TerminalSpawnOptions,
    ) -> Result<TerminalDescriptor, ControlError> {
        let expected = session.id;
        let response = self.request_attached_with_deadline(
            ClientRequest::Spawn { session, options },
            expected,
            Instant::now() + TERMINAL_SPAWN_REPLY_TIMEOUT,
        )?;
        let terminal = match response {
            ServerResponse::Spawned { terminal } if terminal.session.id == expected => terminal,
            ServerResponse::Spawned { terminal } => {
                return Err(ControlError::TerminalMismatch {
                    expected,
                    actual: terminal.session.id,
                });
            }
            response => return Err(unexpected_response("a spawned terminal", &response)),
        };
        self.terminal_streams.insert(expected);
        self.read_attachment_replay(expected)?;
        Ok(terminal)
    }

    pub fn retry_pending_terminal_save(
        &mut self,
        pane: crate::model::CardId,
        terminal_id: TerminalId,
    ) -> Result<(), ControlError> {
        match self.request_strict(ClientRequest::RetryPendingTerminalSave { pane, terminal_id })? {
            ServerResponse::Accepted => Ok(()),
            response => Err(unexpected_response(
                "a terminal save acknowledgement",
                &response,
            )),
        }
    }

    pub fn complete_pending_terminal(
        &mut self,
        pane: crate::model::CardId,
        terminal_id: TerminalId,
        options: TerminalSpawnOptions,
    ) -> Result<TerminalDescriptor, ControlError> {
        // Persistence can fail after publication subscribed this connection.
        // Keep receiving this exact worker's output during recovery RPCs even
        // when completion returns an error; envelope and foreign-ID checks stay.
        self.terminal_streams.insert(terminal_id);
        let response = self.request_attached(
            ClientRequest::CompletePendingTerminal {
                pane,
                terminal_id,
                options,
            },
            terminal_id,
        )?;
        let terminal = match response {
            ServerResponse::Spawned { terminal } if terminal.session.id == terminal_id => terminal,
            ServerResponse::Spawned { terminal } => {
                return Err(ControlError::TerminalMismatch {
                    expected: terminal_id,
                    actual: terminal.session.id,
                });
            }
            response => return Err(unexpected_response("a reserved terminal", &response)),
        };
        self.read_attachment_replay(terminal_id)?;
        Ok(terminal)
    }

    pub fn write(&mut self, terminal_id: TerminalId, bytes: Vec<u8>) -> Result<(), ControlError> {
        self.attach_and_synchronize(terminal_id)?;
        let action = self.expect_accepted(ClientRequest::Input { terminal_id, bytes }, terminal_id);
        self.finish_attachment(terminal_id, action)
    }

    pub fn close_terminal(&mut self, terminal_id: TerminalId) -> Result<(), ControlError> {
        self.attach_and_synchronize(terminal_id)?;
        let action = self
            .request_attached_with_deadline(
                ClientRequest::ShutdownTerminal { terminal_id },
                terminal_id,
                Instant::now() + TERMINAL_CLOSE_TIMEOUT,
            )
            .and_then(|response| match response {
                ServerResponse::Accepted => Ok(()),
                response => Err(unexpected_response("request acceptance", &response)),
            });
        match action {
            // Accepted confirms retirement, which already removed this
            // subscription. Detaching that retired ID would hide success.
            Ok(()) => Ok(()),
            Err(error) => self.finish_attachment(terminal_id, Err(error)),
        }
    }

    pub fn release_completed_terminal(
        &mut self,
        session: crate::model::TerminalSession,
        allow_active: bool,
    ) -> Result<terminal::ipc::TerminalCloseResult, ControlError> {
        let id = session.id;
        // A completed PTY can still own a native provider actor. Its explicit
        // close must allow the same bounded teardown as closing the chat.
        match self.request_with_deadline(
            ClientRequest::ReleaseCompletedTerminal {
                session,
                allow_active,
            },
            Instant::now() + CHAT_CLOSE_TIMEOUT,
        )? {
            ServerResponse::TerminalCloseChecked {
                terminal_id,
                outcome,
            } if terminal_id == id => Ok(outcome),
            response => Err(unexpected_response("completed terminal release", &response)),
        }
    }

    pub fn terminal_removal_basis(
        &mut self,
        source: crate::model::TerminalSession,
    ) -> Result<crate::workspace_model::views::TerminalRemovalBasis, ControlError> {
        match self.request_strict(ClientRequest::ReadTerminalRemovalBasis { source })? {
            ServerResponse::TerminalRemovalBasis(basis) => Ok(basis),
            response => Err(unexpected_response("terminal removal basis", &response)),
        }
    }

    pub fn captured_terminal_removal_basis(
        &mut self,
        capture: crate::workspace_model::views::CapturedTerminalSource,
    ) -> Result<crate::workspace_model::views::TerminalRemovalBasis, ControlError> {
        match self.request_strict(ClientRequest::ReadCapturedTerminalRemovalBasis { capture })? {
            ServerResponse::TerminalRemovalBasis(basis) => Ok(basis),
            response => Err(unexpected_response("captured terminal source", &response)),
        }
    }

    pub fn close_terminal_source(
        &mut self,
        session: crate::model::TerminalSession,
        basis: crate::workspace_model::views::TerminalRemovalBasis,
        completed_only: bool,
        allow_active: bool,
    ) -> Result<terminal::ipc::TerminalCloseResult, ControlError> {
        self.close_captured_terminal_source(session, basis, completed_only, allow_active, None)
    }

    pub fn close_captured_terminal_source(
        &mut self,
        session: crate::model::TerminalSession,
        basis: crate::workspace_model::views::TerminalRemovalBasis,
        completed_only: bool,
        allow_active: bool,
        capture: Option<crate::workspace_model::views::CapturedTerminalSource>,
    ) -> Result<terminal::ipc::TerminalCloseResult, ControlError> {
        let terminal_id = session.id;
        if !completed_only && let Err(error) = self.attach_and_synchronize(terminal_id) {
            // The cleanup request has not been sent. Keep disappearance
            // distinct from an unconfirmed reply after cleanup admission.
            return Err(match error {
                ControlError::Remote {
                    code: ProtocolErrorCode::TerminalNotFound,
                    retryable: false,
                    ..
                } => ControlError::Remote {
                    code: ProtocolErrorCode::TerminalCloseSourceAbsent,
                    message: terminal::ipc::TERMINAL_CLOSE_SOURCE_ABSENT.into(),
                    retryable: false,
                },
                error => error,
            });
        }
        let request = ClientRequest::CloseTerminalSource {
            session,
            basis,
            completed_only,
            allow_active,
            capture,
        };
        let result = (if completed_only {
            self.request_with_deadline(request, Instant::now() + CHAT_CLOSE_TIMEOUT)
        } else {
            self.request_attached_with_deadline(
                request,
                terminal_id,
                Instant::now() + TERMINAL_CLOSE_TIMEOUT,
            )
        })
        .and_then(|response| match response {
            ServerResponse::TerminalCloseChecked {
                terminal_id: actual,
                outcome,
            } if actual == terminal_id => Ok(outcome),
            response => Err(unexpected_response(
                "a source-checked terminal close",
                &response,
            )),
        });
        if completed_only || matches!(result, Ok(terminal::ipc::TerminalCloseResult::Closed)) {
            result
        } else {
            self.finish_attachment(terminal_id, result)
        }
    }

    pub fn close_terminal_checked(
        &mut self,
        terminal_id: TerminalId,
        allow_active: bool,
    ) -> Result<terminal::ipc::TerminalCloseResult, ControlError> {
        self.attach_and_synchronize(terminal_id)?;
        let action = self
            .request_attached_with_deadline(
                ClientRequest::CloseTerminalChecked {
                    terminal_id,
                    allow_active,
                },
                terminal_id,
                Instant::now() + TERMINAL_CLOSE_TIMEOUT,
            )
            .and_then(|response| match response {
                ServerResponse::TerminalCloseChecked {
                    terminal_id: actual,
                    outcome,
                } if actual == terminal_id => Ok(outcome),
                response => Err(unexpected_response("a checked terminal close", &response)),
            });
        match action {
            Ok(terminal::ipc::TerminalCloseResult::Closed) => {
                Ok(terminal::ipc::TerminalCloseResult::Closed)
            }
            // Active, unknown, and failed decisions still own the ordinary
            // attachment cleanup path; preserve its existing error behavior.
            result => self.finish_attachment(terminal_id, result),
        }
    }

    /// Attach, read and acknowledge a current snapshot, and detach within one budget.
    /// Closing an unfinished exchange lets the daemon release the attachment.
    pub fn snapshot(&mut self, terminal_id: TerminalId) -> Result<RenderedSnapshot, ControlError> {
        let timeout = if crate::device::is_remote() || crate::device::is_bridge_stream(&self.stream)
        {
            DEVICE_SNAPSHOT_TIMEOUT
        } else {
            io_timeout()
        };
        let deadline = Instant::now() + timeout;
        let budget = Some(RequestDeadline::TerminalAttachment(deadline));
        let timeout_at = |phase| ControlError::SnapshotTimeout {
            phase,
            budget: timeout,
        };
        let map_timeout = |phase| {
            move |error| {
                if terminal_attachment_timed_out(&error, deadline) {
                    timeout_at(phase)
                } else {
                    error
                }
            }
        };
        // A hidden worker can replay the screen it last published before it
        // was hidden. Skip that grid and ask for the replay once shown, when
        // the daemon's viewport read waits for the revealed screen.
        let cursor = |generation| ResumeCursor {
            terminal_id,
            generation,
            // Snapshot renders the grid and has no use for past events.
            event_sequence: u64::MAX,
        };
        self.attach_replay_before(cursor(SUPPRESS_GRID_REPLAY), Some(deadline))
            .map_err(map_timeout("attaching to the terminal"))?;
        let visible = self
            .expect_accepted_before(
                ClientRequest::SetVisibility {
                    terminal_id,
                    visibility: TerminalVisibility::Visible,
                },
                terminal_id,
                budget,
            )
            .map_err(map_timeout("making the terminal visible"));
        if let Err(error) = visible {
            return self.finish_snapshot(terminal_id, deadline, Err(error));
        }
        let phase = "reading the terminal snapshot";
        let (_, replay) = self
            .attach_replay_before(cursor(0), Some(deadline))
            .map_err(map_timeout(phase))?;
        let result = self
            .current_snapshot(terminal_id, replay, deadline)
            .map_err(map_timeout(phase))
            .and_then(|snapshot| snapshot.ok_or_else(|| timeout_at(phase)))
            .and_then(|snapshot| {
                self.acknowledge_snapshot(&snapshot, deadline)
                    .map_err(map_timeout("acknowledging the terminal snapshot"))?;
                Ok(snapshot)
            });
        self.finish_snapshot(terminal_id, deadline, result)
    }

    /// Wait for a matching current snapshot. An expired exchange closes this
    /// connection so the daemon can clean up an unfinished attachment.
    pub fn wait_for_text(
        &mut self,
        terminal_id: TerminalId,
        text: &str,
        timeout: Duration,
    ) -> Result<RenderedSnapshot, ControlError> {
        let deadline = Instant::now()
            .checked_add(timeout)
            .ok_or(ControlError::InvalidTimeout)?;
        let timed_out = |error: &ControlError| {
            matches!(error, ControlError::WaitTimeout { .. })
                || terminal_attachment_timed_out(error, deadline)
        };
        let budget = Some(RequestDeadline::TerminalAttachment(deadline));
        let result = (|| {
            self.attach_and_synchronize_before(terminal_id, Some(deadline))?;
            let result = self
                .expect_accepted_before(
                    ClientRequest::SetVisibility {
                        terminal_id,
                        visibility: TerminalVisibility::Visible,
                    },
                    terminal_id,
                    budget,
                )
                .and_then(|()| self.wait_attached(terminal_id, text, deadline));
            match result {
                Ok(snapshot) => {
                    let released = self
                        .acknowledge_snapshot(&snapshot, deadline)
                        .and_then(|()| self.detach_before(terminal_id, budget));
                    match released {
                        Ok(()) => Ok(snapshot),
                        Err(error) => {
                            self.close_terminal_connection();
                            // Text was already observed. Only cleanup ran
                            // out of time, so the requested wait succeeded.
                            if timed_out(&error) {
                                Ok(snapshot)
                            } else {
                                Err(error)
                            }
                        }
                    }
                }
                Err(error) => {
                    if !timed_out(&error) && self.detach_before(terminal_id, budget).is_err() {
                        self.close_terminal_connection();
                    }
                    Err(error)
                }
            }
        })();
        result.map_err(|error| {
            if timed_out(&error) {
                // A request or frame may still be in flight. Dropping the
                // connection lets the daemon release all of its attachments.
                self.close_terminal_connection();
                ControlError::WaitTimeout {
                    terminal_id,
                    text: text.to_owned(),
                }
            } else {
                error
            }
        })
    }

    fn close_terminal_connection(&mut self) {
        let _ = self.stream.shutdown(std::net::Shutdown::Both);
        self.terminal_streams.clear();
    }

    pub fn shutdown_preflight(&mut self) -> Result<ShutdownPreflight, ControlError> {
        match self.request_strict(ClientRequest::ShutdownV1 {
            version: SHUTDOWN_VERSION,
            operation: ShutdownOperation::Preflight,
        })? {
            ServerResponse::ShutdownPreflight(preflight) => Ok(preflight),
            ServerResponse::ShutdownOutcome(outcome) => {
                Err(ControlError::ShutdownRejected(outcome))
            }
            response => Err(unexpected_response("shutdown preflight", &response)),
        }
    }

    pub fn prepare_upgrade(
        &mut self,
        capability: ShutdownCapability,
        relaunch_agents: bool,
    ) -> Result<(u64, u64), ControlError> {
        match self.request_strict(ClientRequest::PrepareUpgrade {
            capability,
            relaunch_agents,
        })? {
            ServerResponse::UpgradePrepared { terminals, chats } => Ok((terminals, chats)),
            response => Err(unexpected_response("an upgrade checkpoint", &response)),
        }
    }

    pub fn upgrade_impact(
        &mut self,
        policy: crate::update::impact::Policy,
    ) -> Result<crate::update::impact::DaemonImpact, ControlError> {
        self.upgrade_impact_with_deadline(policy, Instant::now() + Duration::from_secs(30))
    }

    /// Preview may scan a large owned inventory. Its complete operation has a
    /// separate budget; individual reads and unsolicited traffic cannot renew it.
    pub(crate) fn upgrade_impact_with_deadline(
        &mut self,
        policy: crate::update::impact::Policy,
        deadline: Instant,
    ) -> Result<crate::update::impact::DaemonImpact, ControlError> {
        match self.request_with_deadline(ClientRequest::UpgradeImpact { policy }, deadline)? {
            ServerResponse::UpgradeImpact(impact) => Ok(impact),
            response => Err(unexpected_response("update impact", &response)),
        }
    }

    pub fn prepare_confirmed_upgrade(
        &mut self,
        impact: crate::update::impact::DaemonImpact,
        relaunch_agents: bool,
    ) -> Result<(u64, u64), ControlError> {
        match self.request_with_deadline(
            ClientRequest::PrepareConfirmedUpgrade {
                impact,
                relaunch_agents,
            },
            Instant::now() + Duration::from_secs(60),
        )? {
            ServerResponse::UpgradePrepared { terminals, chats } => Ok((terminals, chats)),
            response => Err(unexpected_response(
                "confirmed upgrade checkpoint",
                &response,
            )),
        }
    }

    pub fn daemon_version(&mut self) -> Result<String, ControlError> {
        match self.request_strict(ClientRequest::BuildInfo)? {
            ServerResponse::BuildInfo { version } => Ok(version),
            response => Err(unexpected_response("daemon build information", &response)),
        }
    }

    /// The provider CLIs visible to the selected daemon.
    pub fn provider_status(
        &mut self,
    ) -> Result<Vec<crate::account::provider_install::ProviderStatus>, ControlError> {
        self.provider_operation(ClientRequest::ProviderStatus, Duration::from_secs(20))
    }

    /// Check the official release channel and update an eligible installation.
    pub fn provider_update(
        &mut self,
        provider: crate::agent::Provider,
    ) -> Result<Vec<crate::account::provider_install::ProviderStatus>, ControlError> {
        self.provider_operation(
            ClientRequest::ProviderUpdate { provider },
            PROVIDER_MAINTENANCE_TIMEOUT,
        )
    }

    /// Provision a managed install without replacing an existing external CLI.
    pub fn provider_manage(
        &mut self,
        provider: crate::agent::Provider,
    ) -> Result<Vec<crate::account::provider_install::ProviderStatus>, ControlError> {
        self.provider_operation(
            ClientRequest::ProviderManage { provider },
            PROVIDER_MAINTENANCE_TIMEOUT,
        )
    }

    fn provider_operation(
        &mut self,
        request: ClientRequest,
        timeout: Duration,
    ) -> Result<Vec<crate::account::provider_install::ProviderStatus>, ControlError> {
        match self.request_with_deadline(request, Instant::now() + timeout)? {
            ServerResponse::ProviderStatus(providers) => Ok(providers),
            response => Err(unexpected_response("provider status", &response)),
        }
    }

    /// Answered during startup recovery, when other requests are refused.
    pub fn startup_state(&mut self) -> Result<terminal::ipc::StartupState, ControlError> {
        self.startup_state_with_deadline(Instant::now() + io_timeout())
    }

    pub(crate) fn startup_state_with_deadline(
        &mut self,
        deadline: Instant,
    ) -> Result<terminal::ipc::StartupState, ControlError> {
        match self.request_with_deadline(ClientRequest::StartupState, deadline)? {
            ServerResponse::StartupState(state) => Ok(state),
            response => Err(unexpected_response("daemon startup state", &response)),
        }
    }

    /// Read the serving daemon's version and lifecycle state without starting it.
    pub fn daemon_status(&mut self) -> Result<terminal::ipc::DaemonStatus, ControlError> {
        if self.protocol() < terminal::ipc::DAEMON_STATUS_PROTOCOL {
            return Ok(terminal::ipc::DaemonStatus {
                version: self.daemon_version()?,
                startup: self.startup_state()?,
                shutdown: None,
            });
        }
        match self.request_strict(ClientRequest::DaemonStatus)? {
            ServerResponse::DaemonStatus(status) => Ok(status),
            response => Err(unexpected_response("daemon status", &response)),
        }
    }

    pub fn candidates(
        &mut self,
        authority: Authority,
        request: crate::candidates::Request,
    ) -> Result<crate::candidates::Response, ControlError> {
        if self.protocol() < terminal::ipc::CANDIDATES_PROTOCOL {
            return Err(ControlError::UnsupportedVersion {
                actual: self.protocol(),
            });
        }
        let deadline = Instant::now() + AGENT_SUBMIT_TIMEOUT;
        match self
            .request_with_deadline(ClientRequest::Candidates { authority, request }, deadline)?
        {
            ServerResponse::Candidates(response) => Ok(*response),
            response => Err(unexpected_response("candidates", &response)),
        }
    }

    /// Read this before paging so a change during the list read leaves a
    /// newer token for the next check. A peer without support returns `None`.
    pub fn candidate_revision(
        &mut self,
    ) -> Result<Option<crate::candidates::Revision>, ControlError> {
        self.request_named(terminal::ipc::named::CandidateRevision)
    }

    /// Reads a filtered page when supported. The legacy list remains available
    /// through `candidates` on a peer without this capability.
    pub fn list_candidates(
        &mut self,
        filter: crate::candidates::ListFilter,
        before: Option<i64>,
        limit: u16,
    ) -> Result<Option<crate::candidates::ListRowsPage>, ControlError> {
        self.request_named_until(
            terminal::ipc::named::CandidateList {
                filter,
                before,
                limit,
            },
            Instant::now() + AGENT_SUBMIT_TIMEOUT,
        )
    }

    pub fn shutdown_with_policy(
        &mut self,
        require_empty: bool,
        expected_generation: Option<u64>,
    ) -> Result<ShutdownOutcome, ControlError> {
        self.shutdown_operation(ShutdownOperation::Stop {
            require_empty,
            expected_generation,
        })
    }

    pub fn confirm_shutdown(
        &mut self,
        capability: ShutdownCapability,
    ) -> Result<ShutdownOutcome, ControlError> {
        self.shutdown_operation(ShutdownOperation::Confirm { capability })
    }

    fn shutdown_operation(
        &mut self,
        operation: ShutdownOperation,
    ) -> Result<ShutdownOutcome, ControlError> {
        match self.request_strict(ClientRequest::ShutdownV1 {
            version: SHUTDOWN_VERSION,
            operation,
        })? {
            ServerResponse::ShutdownOutcome(outcome) => Ok(outcome),
            response => Err(unexpected_response("shutdown outcome", &response)),
        }
    }

    fn wait_attached(
        &mut self,
        terminal_id: TerminalId,
        text: &str,
        deadline: Instant,
    ) -> Result<RenderedSnapshot, ControlError> {
        while Instant::now() < deadline {
            if let Some(snapshot) = self.request_snapshot(terminal_id, deadline)? {
                if snapshot.text.contains(text) {
                    if Instant::now() >= deadline {
                        break;
                    }
                    return Ok(snapshot);
                }
                self.acknowledge_snapshot(&snapshot, deadline)?;
            }
            let now = Instant::now();
            if now < deadline {
                thread::sleep(WAIT_POLL_INTERVAL.min(deadline.saturating_duration_since(now)));
            }
        }
        Err(ControlError::WaitTimeout {
            terminal_id,
            text: text.to_owned(),
        })
    }

    fn current_snapshot(
        &mut self,
        terminal_id: TerminalId,
        replay: Option<TerminalSnapshot>,
        deadline: Instant,
    ) -> Result<Option<RenderedSnapshot>, ControlError> {
        if let Some(snapshot) = replay {
            return RenderedSnapshot::from_snapshot(terminal_id, snapshot).map(Some);
        }
        poll_snapshot_until(deadline, Instant::now, || {
            self.request_snapshot(terminal_id, deadline)
        })
    }

    fn finish_snapshot(
        &mut self,
        terminal_id: TerminalId,
        deadline: Instant,
        result: Result<RenderedSnapshot, ControlError>,
    ) -> Result<RenderedSnapshot, ControlError> {
        let budget = Some(RequestDeadline::TerminalAttachment(deadline));
        match result {
            Ok(snapshot) => {
                if self.detach_before(terminal_id, budget).is_err() {
                    // The snapshot is already acknowledged. Disconnect can
                    // release the attachment if the detach failed.
                    self.close_terminal_connection();
                }
                Ok(snapshot)
            }
            Err(error) => {
                // A correlated refusal leaves the stream ready for detach.
                // Any unfinished or invalid exchange needs a disconnect.
                if !matches!(error, ControlError::Remote { .. })
                    || self.detach_before(terminal_id, budget).is_err()
                {
                    self.close_terminal_connection();
                }
                Err(error)
            }
        }
    }

    fn request_snapshot(
        &mut self,
        terminal_id: TerminalId,
        deadline: Instant,
    ) -> Result<Option<RenderedSnapshot>, ControlError> {
        let response = self.request_attached_before(
            ClientRequest::Snapshot {
                terminal_id,
                after_generation: 0,
            },
            terminal_id,
            Some(RequestDeadline::TerminalAttachment(deadline)),
        )?;
        match response {
            ServerResponse::Snapshot {
                terminal_id: actual,
                snapshot,
            } if actual == terminal_id => snapshot
                .map(|snapshot| RenderedSnapshot::from_snapshot(terminal_id, snapshot))
                .transpose(),
            ServerResponse::Snapshot {
                terminal_id: actual,
                ..
            } => Err(ControlError::TerminalMismatch {
                expected: terminal_id,
                actual,
            }),
            response => Err(unexpected_response("a terminal snapshot", &response)),
        }
    }

    fn acknowledge_snapshot(
        &mut self,
        snapshot: &RenderedSnapshot,
        deadline: Instant,
    ) -> Result<(), ControlError> {
        self.expect_accepted_before(
            ClientRequest::AcknowledgeRedraw {
                terminal_id: snapshot.terminal_id,
                generation: snapshot.generation,
            },
            snapshot.terminal_id,
            Some(RequestDeadline::TerminalAttachment(deadline)),
        )
    }

    fn attach_and_synchronize(
        &mut self,
        terminal_id: TerminalId,
    ) -> Result<TerminalDescriptor, ControlError> {
        self.attach_and_synchronize_before(terminal_id, None)
    }

    fn attach_and_synchronize_before(
        &mut self,
        terminal_id: TerminalId,
        deadline: Option<Instant>,
    ) -> Result<TerminalDescriptor, ControlError> {
        self.attach_replay_before(
            ResumeCursor {
                terminal_id,
                generation: 0,
                event_sequence: 0,
            },
            deadline,
        )
        .map(|(terminal, _)| terminal)
    }

    fn attach_replay_before(
        &mut self,
        cursor: ResumeCursor,
        deadline: Option<Instant>,
    ) -> Result<(TerminalDescriptor, Option<TerminalSnapshot>), ControlError> {
        let terminal_id = cursor.terminal_id;
        let attached = self
            .request_attached_before(
                ClientRequest::Attach {
                    terminal_id,
                    after_generation: cursor.generation,
                    after_event_sequence: cursor.event_sequence,
                },
                terminal_id,
                deadline.map(RequestDeadline::TerminalAttachment),
            )
            .and_then(|response| {
                let terminal = match response {
                    ServerResponse::Attached { terminal } if terminal.session.id == terminal_id => {
                        terminal
                    }
                    ServerResponse::Attached { terminal } => {
                        return Err(ControlError::TerminalMismatch {
                            expected: terminal_id,
                            actual: terminal.session.id,
                        });
                    }
                    response => {
                        return Err(unexpected_response("a terminal attachment", &response));
                    }
                };
                self.terminal_streams.insert(terminal_id);
                let snapshot = self.read_attachment_replay_before(terminal_id, deadline)?;
                Ok((terminal, snapshot))
            });
        if deadline.is_some() {
            attached
                .and_then(|attached| self.restore_read_timeout().map(|()| attached))
                .inspect_err(|_| {
                    // Even an error reply can follow creation of the daemon's
                    // subscription, before it could prepare the replay.
                    self.close_terminal_connection();
                })
        } else {
            attached
        }
    }

    fn read_attachment_replay(&mut self, terminal_id: TerminalId) -> Result<(), ControlError> {
        self.read_attachment_replay_before(terminal_id, None)
            .map(|_| ())
    }

    fn read_attachment_replay_before(
        &mut self,
        terminal_id: TerminalId,
        deadline: Option<Instant>,
    ) -> Result<Option<TerminalSnapshot>, ControlError> {
        let budget = deadline.map(|deadline| deadline.saturating_duration_since(Instant::now()));
        let mut replay: Option<TerminalSnapshot> = None;
        loop {
            let envelope = self.read_envelope_before(deadline, budget)?;
            self.validate_pinned_envelope(&envelope)?;
            if envelope.request_id.is_some() {
                return Err(ControlError::RequestIdMismatch {
                    expected: self.next_request_id,
                    actual: envelope.request_id,
                });
            }
            match envelope.message {
                ServerMessage::TerminalWorker {
                    terminal_id: actual,
                    ..
                }
                | ServerMessage::Redraw {
                    terminal_id: actual,
                    ..
                }
                | ServerMessage::TerminalObserved {
                    terminal_id: actual,
                    ..
                }
                | ServerMessage::Event {
                    terminal_id: actual,
                    ..
                } if actual == terminal_id => {}
                ServerMessage::Snapshot {
                    terminal_id: actual,
                    snapshot,
                } if actual == terminal_id => {
                    if replay
                        .as_ref()
                        .is_none_or(|seen| snapshot.generation >= seen.generation)
                    {
                        replay = Some(snapshot);
                    }
                }
                ServerMessage::Synchronized {
                    terminal_id: actual,
                    generation,
                    ..
                } if actual == terminal_id => {
                    return Ok(replay.filter(|snapshot| {
                        snapshot.generation >= generation
                            && !snapshot.detached
                            && matches!(
                                snapshot.content,
                                crate::terminal_ipc::SnapshotContent::Full { .. }
                            )
                    }));
                }
                // A subscribed connection can be told about another client's
                // terminal at any point, including mid-replay.
                message => {
                    if let Some(message) = self.absorb(message) {
                        return Err(ControlError::UnexpectedMessage {
                            expected: "the terminal attachment replay",
                            actual: message_name(&message),
                        });
                    }
                }
            }
        }
    }

    fn finish_attachment<T>(
        &mut self,
        terminal_id: TerminalId,
        result: Result<T, ControlError>,
    ) -> Result<T, ControlError> {
        let detached = self.detach(terminal_id);
        match result {
            Err(error) => Err(error),
            Ok(value) => detached.map(|()| value),
        }
    }

    fn detach(&mut self, terminal_id: TerminalId) -> Result<(), ControlError> {
        self.detach_before(terminal_id, None)
    }

    fn detach_before(
        &mut self,
        terminal_id: TerminalId,
        deadline: Option<RequestDeadline>,
    ) -> Result<(), ControlError> {
        match self.request_attached_before(
            ClientRequest::Detach { terminal_id },
            terminal_id,
            deadline,
        )? {
            ServerResponse::Detached => Ok(()),
            response => Err(unexpected_response("a terminal detach", &response)),
        }
    }

    fn expect_accepted(
        &mut self,
        request: ClientRequest,
        terminal_id: TerminalId,
    ) -> Result<(), ControlError> {
        self.expect_accepted_before(request, terminal_id, None)
    }

    fn expect_accepted_before(
        &mut self,
        request: ClientRequest,
        terminal_id: TerminalId,
        deadline: Option<RequestDeadline>,
    ) -> Result<(), ControlError> {
        match self.request_attached_before(request, terminal_id, deadline)? {
            ServerResponse::Accepted => Ok(()),
            response => Err(unexpected_response("request acceptance", &response)),
        }
    }

    /// `request` as the calling session makes it on the selected device.
    ///
    /// A session's own capability names it only to this computer's daemon.
    /// On another device, the first request that carries it proves the
    /// session's lineage on this connection instead: the device sends a
    /// nonce, this computer's daemon signs it if a person allowed sessions
    /// here to use the device, and the device answers with a capability for
    /// that lineage, which every request of this connection then carries.
    ///
    /// The capability lapses unless the connection proves itself again, so
    /// a proved connection does so every
    /// [`CAPABILITY_RENEWAL`](crate::device_trust::CAPABILITY_RENEWAL) before
    /// its next request, whatever it is. This computer's daemon then vouches
    /// for the session as it is now: refusing once agents are denied, the
    /// device unlinked or the session ended, and with its current mode.
    fn for_device_with(
        &mut self,
        request: ClientRequest,
        sign: Signer,
        deadline: Option<Instant>,
    ) -> Result<ClientRequest, ControlError> {
        // A proof's own requests are part of renewal.
        if !matches!(
            request,
            ClientRequest::PeerChallenge | ClientRequest::PeerAuthenticate { .. }
        ) {
            self.renew_device_peer(sign, deadline)?;
        }
        let session = match &request {
            ClientRequest::Agent { authority, .. }
            | ClientRequest::Automation { authority, .. }
            | ClientRequest::Command { authority, .. }
            | ClientRequest::Authenticate { authority } => authority,
            _ => return Ok(request),
        };
        let Some(device) = crate::device::selected() else {
            return Ok(request);
        };
        if session.token().is_none() {
            return Ok(request);
        }
        let peer = match &self.device_peer {
            Some(peer) => peer.capability.clone(),
            None => {
                let proved = Instant::now();
                let peer = self.prove_session(session.clone(), &device.name, sign, deadline)?;
                self.device_peer = Some(DevicePeer {
                    capability: peer.clone(),
                    proved,
                    session: session.clone(),
                    device: device.name.clone(),
                });
                peer
            }
        };
        Ok(match request {
            ClientRequest::Agent { operation, .. } => ClientRequest::Agent {
                authority: peer,
                operation,
            },
            ClientRequest::Automation { operation, .. } => ClientRequest::Automation {
                authority: peer,
                operation,
            },
            ClientRequest::Command { operation, .. } => ClientRequest::Command {
                authority: peer,
                operation,
            },
            ClientRequest::Authenticate { .. } => ClientRequest::Authenticate { authority: peer },
            request => request,
        })
    }

    fn renew_device_peer(
        &mut self,
        sign: Signer,
        deadline: Option<Instant>,
    ) -> Result<(), ControlError> {
        if let Some(peer) = &self.device_peer
            && peer.proved.elapsed() >= crate::device_trust::CAPABILITY_RENEWAL
        {
            let (session, device) = (peer.session.clone(), peer.device.clone());
            // A refusal ends the connection's use of the device; nothing
            // falls back to the capability it held.
            self.device_peer = None;
            // Timed from before the device issues it, so it is renewed early
            // rather than late.
            let proved = Instant::now();
            self.device_peer = Some(DevicePeer {
                capability: self.prove_session(session.clone(), &device, sign, deadline)?,
                proved,
                session,
                device,
            });
        }
        Ok(())
    }

    fn device_proof_request(
        &mut self,
        request: ClientRequest,
        deadline: Option<Instant>,
    ) -> Result<ServerResponse, ControlError> {
        // Renewal can run on a streaming connection. The response reader
        // absorbs events for every terminal already in terminal_streams.
        match deadline {
            Some(deadline) => {
                self.request_until(request, None, RequestDeadline::TerminalList(deadline))
            }
            None => self.request_strict(request),
        }
    }

    fn prove_session(
        &mut self,
        session: Authority,
        device: &str,
        sign: Signer,
        deadline: Option<Instant>,
    ) -> Result<Authority, ControlError> {
        // A daemon that answered, refusing or unable to use its device
        // links, is not a connection failure: say which computer and why,
        // rather than suggest starting the device's daemon.
        let answered = |whose: String| {
            move |error: ControlError| match error {
                ControlError::Remote {
                    code: ProtocolErrorCode::PermissionDenied,
                    message,
                    ..
                } => ControlError::DeviceAccess(message),
                ControlError::Remote {
                    code: ProtocolErrorCode::Internal,
                    message,
                    ..
                } => ControlError::DeviceAccess(format!("{whose}: {message}")),
                error => error,
            }
        };
        let nonce = match self.device_proof_request(ClientRequest::PeerChallenge, deadline)? {
            ServerResponse::PeerChallenge { nonce } => nonce,
            response => return Err(unexpected_response("a device challenge", &response)),
        };
        let (peer, claim, proof) = match sign(
            ClientRequest::SignDeviceChallenge {
                authority: session,
                device: device.to_owned(),
                nonce,
            },
            deadline,
        )
        .map_err(answered(
            "This computer could not vouch for the session".to_owned(),
        ))? {
            ServerResponse::DeviceProof { peer, claim, proof } => (peer, claim, proof),
            response => return Err(unexpected_response("a device proof", &response)),
        };
        match self
            .device_proof_request(
                ClientRequest::PeerAuthenticate { peer, claim, proof },
                deadline,
            )
            .map_err(answered(format!(
                "{device} could not check this computer's proof"
            )))? {
            ServerResponse::PeerAuthenticated { authority } => Ok(authority),
            response => Err(unexpected_response("a device capability", &response)),
        }
    }

    /// Proves this connection, made to a device, as this computer's daemon
    /// carrying its sessions' mail: `sign` gives the peer the device's link
    /// knows this computer as and the relay proof for the device's challenge.
    /// `false` from a device whose daemon predates the relay.
    #[cfg(feature = "host")]
    pub fn prove_relay(
        &mut self,
        sign: impl FnOnce(
            &[u8; crate::device_trust::SECRET_BYTES],
        )
            -> Result<(uuid::Uuid, [u8; crate::device_trust::SECRET_BYTES]), ControlError>,
        deadline: Instant,
    ) -> Result<bool, ControlError> {
        use crate::{device_trust::Relay, terminal_ipc::named::Operation as _};
        if !self.supports(Relay::CAPABILITY) {
            return Ok(false);
        }
        let nonce = match self.device_proof_request(ClientRequest::PeerChallenge, Some(deadline))? {
            ServerResponse::PeerChallenge { nonce } => nonce,
            response => return Err(unexpected_response("a device challenge", &response)),
        };
        let (peer, proof) = sign(&nonce)?;
        match self.relay(Relay::Authenticate { peer, proof }, deadline)? {
            Some(crate::device_trust::RelayReply::Authenticated) => Ok(true),
            Some(_) => Err(ControlError::UnexpectedMessage {
                expected: "a relay's authentication",
                actual: "another relay reply",
            }),
            None => Ok(false),
        }
    }

    /// One request of a connection [`Self::prove_relay`] proved; `None`
    /// from a device whose daemon predates the relay.
    #[cfg(feature = "host")]
    pub fn relay(
        &mut self,
        request: crate::device_trust::Relay,
        deadline: Instant,
    ) -> Result<Option<crate::device_trust::RelayReply>, ControlError> {
        self.request_named_until(request, deadline)
    }

    /// A person's request about this daemon's device links and peers.
    pub fn device_trust(
        &mut self,
        request: crate::device_trust::Request,
    ) -> Result<crate::device_trust::Reply, ControlError> {
        match self.request_strict(ClientRequest::DeviceTrust { request })? {
            ServerResponse::DeviceTrust(reply) => Ok(reply),
            response => Err(unexpected_response("a device link reply", &response)),
        }
    }

    pub fn device_operation(
        &mut self,
        operation: crate::device_service::Operation,
    ) -> Result<crate::device_service::Reply, ControlError> {
        self.device_operation_by(
            operation,
            RequestDeadline::Request(Instant::now() + DEVICE_OPERATION_DEADLINE),
        )
    }

    #[cfg(feature = "ui")]
    pub(crate) fn device_read_until(
        &mut self,
        operation: crate::device_service::Operation,
        deadline: Instant,
    ) -> Result<crate::device_service::Reply, ControlError> {
        self.device_operation_by(operation, RequestDeadline::DeviceRead(deadline))
    }

    fn device_operation_by(
        &mut self,
        operation: crate::device_service::Operation,
        deadline: RequestDeadline,
    ) -> Result<crate::device_service::Reply, ControlError> {
        match self.request_until(ClientRequest::DeviceOperation { operation }, None, deadline)? {
            ServerResponse::DeviceOperation { reply } => Ok(reply),
            response => Err(unexpected_response("device operation", &response)),
        }
    }

    pub fn device_editor_operation(
        &mut self,
        request: crate::device_service::editor::Request,
    ) -> Result<Option<crate::device_service::editor::Reply>, ControlError> {
        self.request_named_until(request, Instant::now() + DEVICE_OPERATION_DEADLINE)
    }

    /// Reads recorded usage from the selected daemon. `None` means the daemon
    /// did not negotiate this operation. An empty history is still a reply.
    pub fn device_accounts_history(
        &mut self,
    ) -> Result<Option<crate::account::history::UsageHistory>, ControlError> {
        self.request_named_until(
            crate::terminal_ipc::named::AccountsHistory,
            Instant::now() + DEVICE_OPERATION_DEADLINE,
        )
    }

    /// Shows a page in the conversation `request`'s authority belongs to;
    /// `None` from a daemon that predates artifacts.
    pub fn show_artifact(
        &mut self,
        request: crate::terminal_ipc::named::ArtifactShow,
    ) -> Result<Option<crate::artifact::Shown>, ControlError> {
        self.request_named(request)
    }

    /// A part of the device's stored image, or why its store has none;
    /// `None` from a daemon that predates the question.
    pub fn read_image_asset(
        &mut self,
        request: crate::device_service::stored_image::Request,
    ) -> Result<
        Option<<crate::device_service::stored_image::Request as crate::terminal_ipc::named::Operation>::Reply>,
        ControlError,
    >{
        self.request_named_until(request, Instant::now() + DEVICE_OPERATION_DEADLINE)
    }

    #[cfg(feature = "ui")]
    pub fn prepare_terminal_transcript(
        &mut self,
        terminal: TerminalId,
        pending_pane: Option<crate::model::CardId>,
    ) -> Result<Option<PathBuf>, ControlError> {
        self.request_named(crate::terminal_ipc::named::PrepareTerminalTranscript {
            terminal,
            pending_pane,
        })
        .map(|reply| reply.flatten().filter(|path| path.is_absolute()))
    }

    /// Exercises the public control wire in host integration fixtures.
    #[cfg(all(any(test, feature = "test-support"), feature = "host"))]
    pub fn fixture_request(
        &mut self,
        request: ClientRequest,
    ) -> Result<ServerResponse, ControlError> {
        self.request_strict(request)
    }

    pub fn request_strict(
        &mut self,
        request: ClientRequest,
    ) -> Result<ServerResponse, ControlError> {
        self.request(request, None)
    }

    fn request_observation(
        &mut self,
        request: ClientRequest,
        deadline: Option<Instant>,
    ) -> Result<ServerResponse, ControlError> {
        match deadline {
            Some(deadline) => {
                self.request_until(request, None, RequestDeadline::WindowObservation(deadline))
            }
            None => self.request_strict(request),
        }
    }

    fn request_attached(
        &mut self,
        request: ClientRequest,
        terminal_id: TerminalId,
    ) -> Result<ServerResponse, ControlError> {
        self.request_attached_before(request, terminal_id, None)
    }

    fn request_attached_before(
        &mut self,
        request: ClientRequest,
        terminal_id: TerminalId,
        deadline: Option<RequestDeadline>,
    ) -> Result<ServerResponse, ControlError> {
        match deadline {
            Some(deadline) => self.request_until(request, Some(terminal_id), deadline),
            None => self.request(request, Some(terminal_id)),
        }
    }

    fn request(
        &mut self,
        request: ClientRequest,
        streaming_terminal: Option<TerminalId>,
    ) -> Result<ServerResponse, ControlError> {
        self.request_inner(request, streaming_terminal, None)
    }

    /// Sends a correlated request within a caller's absolute I/O deadline.
    pub fn request_with_deadline(
        &mut self,
        request: ClientRequest,
        deadline: Instant,
    ) -> Result<ServerResponse, ControlError> {
        self.request_until(request, None, RequestDeadline::Request(deadline))
    }

    fn request_attached_with_deadline(
        &mut self,
        request: ClientRequest,
        terminal_id: TerminalId,
        deadline: Instant,
    ) -> Result<ServerResponse, ControlError> {
        self.request_until(
            request,
            Some(terminal_id),
            RequestDeadline::Request(deadline),
        )
    }

    fn request_until(
        &mut self,
        request: ClientRequest,
        streaming_terminal: Option<TerminalId>,
        deadline: RequestDeadline,
    ) -> Result<ServerResponse, ControlError> {
        let result = self.request_inner(request, streaming_terminal, Some(deadline));
        self.restore_request_timeouts(result)
    }

    fn restore_request_timeouts<T>(
        &self,
        result: Result<T, ControlError>,
    ) -> Result<T, ControlError> {
        let read_restored = self.restore_read_timeout();
        let write_restored = self
            .stream
            .set_write_timeout(Some(io_timeout()))
            .map_err(ControlError::Configure);
        // Restore both directions even when the request or either restoration fails.
        result.and_then(|response| read_restored.and(write_restored).map(|()| response))
    }

    fn request_inner(
        &mut self,
        request: ClientRequest,
        streaming_terminal: Option<TerminalId>,
        deadline: Option<RequestDeadline>,
    ) -> Result<ServerResponse, ControlError> {
        let inventory_deadline = match deadline {
            Some(RequestDeadline::TerminalList(deadline)) => Some(deadline),
            _ => None,
        };
        let window_deadline = match deadline {
            Some(RequestDeadline::WindowObservation(deadline)) => Some(deadline),
            _ => None,
        };
        #[cfg(feature = "ui")]
        let device_deadline = match deadline {
            Some(RequestDeadline::DeviceRead(deadline)) => Some(deadline),
            _ => None,
        };
        #[cfg(not(feature = "ui"))]
        let device_deadline: Option<Instant> = None;
        let timeout = || {
            #[cfg(feature = "ui")]
            if device_deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                return Some(ControlError::DeviceReadTimeout);
            }
            inventory_deadline
                .filter(|deadline| Instant::now() >= *deadline)
                .map(|_| ControlError::TerminalListTimeout)
                .or_else(|| {
                    window_deadline
                        .filter(|deadline| Instant::now() >= *deadline)
                        .map(|_| ControlError::WindowObservationTimeout)
                })
        };
        if let Some(error) = timeout() {
            return Err(error);
        }
        let proof_deadline = match deadline {
            Some(RequestDeadline::TerminalAttachment(deadline)) => Some(deadline),
            _ => inventory_deadline.or(window_deadline).or(device_deadline),
        };
        let request = self
            .for_device_with(request, sign_here, proof_deadline)
            .map_err(|error| timeout().unwrap_or(error))?;
        let (deadline, list_limited) = match deadline {
            None => (None, false),
            Some(
                RequestDeadline::Request(deadline)
                | RequestDeadline::TerminalAttachment(deadline)
                | RequestDeadline::WindowObservation(deadline),
            ) => (Some(deadline), false),
            #[cfg(feature = "ui")]
            Some(RequestDeadline::DeviceRead(deadline)) => (Some(deadline), false),
            Some(RequestDeadline::TerminalList(deadline)) => {
                let per_request = Instant::now() + io_timeout();
                (Some(deadline.min(per_request)), deadline <= per_request)
            }
        };
        #[cfg(feature = "ui")]
        let health_request = crate::daemon_health::begin();
        let result = self
            .request_inner_unobserved(request, streaming_terminal, deadline)
            .map_err(|error| {
                // An exhausted inventory budget can give a responsive daemon
                // only a few milliseconds for its last page.
                if is_timeout_error(&error) {
                    if list_limited {
                        return ControlError::TerminalListTimeout;
                    }
                    #[cfg(feature = "ui")]
                    if device_deadline.is_some() {
                        return ControlError::DeviceReadTimeout;
                    }
                    if window_deadline.is_some() {
                        // A fast fallback budget is not a daemon health failure.
                        return ControlError::WindowObservationTimeout;
                    }
                }
                error
            });
        #[cfg(feature = "ui")]
        if !matches!(result, Err(ControlError::DeviceReadTimeout)) {
            crate::daemon_health::request(&self.stream, &result, health_request);
        }
        result
    }

    fn take_request_id(&mut self) -> u64 {
        let request_id = self.next_request_id;
        self.next_request_id = self.next_request_id.wrapping_add(1);
        if self.next_request_id == 0 {
            self.next_request_id = 1;
        }
        request_id
    }

    fn request_inner_unobserved(
        &mut self,
        request: ClientRequest,
        streaming_terminal: Option<TerminalId>,
        deadline: Option<Instant>,
    ) -> Result<ServerResponse, ControlError> {
        let reply_timeout = deadline
            .map(|end| end.saturating_duration_since(Instant::now()))
            .unwrap_or(io_timeout());
        let request_id = self.take_request_id();
        let envelope = ClientEnvelope {
            version: self.protocol,
            request_id,
            proof: Some(self.proof.clone()),
            request,
        };
        if let Some(deadline) = deadline {
            // Only the holder's acknowledgement can need the longer spawn
            // budget. Sending its request must still use normal I/O.
            let write_deadline = if matches!(envelope.request, ClientRequest::Spawn { .. }) {
                deadline.min(Instant::now() + io_timeout())
            } else {
                deadline
            };
            write_frame_for(
                self.protocol,
                &mut DeadlineWriter::new(&mut self.stream, write_deadline),
                &envelope,
            )?;
        } else {
            write_frame_for(self.protocol, &mut self.stream, &envelope)?;
        }
        self.requests_written += 1;
        if let Some(attachment) = self.attachment.take() {
            crate::descriptor_frame::send_json_with_fds_until(
                &self.stream,
                &(),
                &[attachment.as_fd()],
                Instant::now() + io_timeout(),
                crate::browser_agent::RELAY_FRAME,
                1,
                crate::descriptor_frame::FrameByteOrder::LittleEndian,
            )
            .map_err(|error| ControlError::Configure(io::Error::other(error)))?;
        }

        loop {
            let (envelope, frame_bytes) =
                self.read_requested_envelope(deadline, Some(reply_timeout))?;
            self.validate_pinned_envelope(&envelope)?;
            match envelope.request_id {
                Some(actual) if actual != request_id => {
                    return Err(ControlError::RequestIdMismatch {
                        expected: request_id,
                        actual: Some(actual),
                    });
                }
                Some(_) => return response_from_message(envelope.message),
                None => self.absorb_for_reply(envelope.message, frame_bytes, streaming_terminal)?,
            }
        }
    }

    fn absorb_for_reply(
        &mut self,
        message: ServerMessage,
        frame_bytes: usize,
        streaming_terminal: Option<TerminalId>,
    ) -> Result<(), ControlError> {
        match self.absorb_counted(message, frame_bytes) {
            #[cfg(feature = "ui")]
            None if self.workspace_backlog.overflow => {
                Err(ControlError::WorkspaceObservationOverflow)
            }
            #[cfg(feature = "ui")]
            None if self.inventory_backlog.overflow => {
                Err(ControlError::TerminalObservationOverflow)
            }
            None => Ok(()),
            Some(message) if streaming_terminal.is_some_and(|id| message_targets(&message, id)) => {
                Ok(())
            }
            // A daemon dropping a connection sends its reason when it can.
            Some(ServerMessage::Error(error)) => Err(ControlError::ConnectionRejected {
                code: error.code,
                message: error.message,
                retryable: error.retryable,
            }),
            Some(message) => Err(ControlError::UnexpectedMessage {
                expected: "a correlated response",
                actual: message_name(&message),
            }),
        }
    }

    /// Takes an unsolicited message this connection asked for, or hands it
    /// back.
    ///
    /// Only a connection that subscribed or attached receives these, at any
    /// point between a request and its response, and it must survive the
    /// request they interrupt.
    fn absorb(&mut self, message: ServerMessage) -> Option<ServerMessage> {
        self.absorb_counted(message, 0)
    }

    fn absorb_counted(
        &mut self,
        message: ServerMessage,
        frame_bytes: usize,
    ) -> Option<ServerMessage> {
        #[cfg(not(feature = "ui"))]
        let _ = frame_bytes;
        match message {
            ServerMessage::TerminalWorker { .. } => {}
            ServerMessage::MobileChanged { topic } if Some(topic) == self.mobile_watch => {
                self.mobile_changed = true;
            }
            ServerMessage::TerminalCreated { terminal } => {
                #[cfg(feature = "ui")]
                self.inventory_backlog
                    .push(&mut self.observed, terminal, frame_bytes);
                #[cfg(not(feature = "ui"))]
                self.observed.push_back(terminal);
            }
            ServerMessage::WorkspaceModelEdited {
                sequence,
                edit,
                effects,
            } => {
                let edge = ModelEdge {
                    sequence,
                    edit,
                    effects,
                };
                #[cfg(feature = "ui")]
                self.workspace_backlog
                    .push(&mut self.observed_model, edge, frame_bytes);
                #[cfg(not(feature = "ui"))]
                self.observed_model.push_back(edge);
            }
            ServerMessage::NotificationsChanged => {
                if !self
                    .observed_notifications
                    .contains(&crate::notifications::Update::Changed)
                {
                    self.observed_notifications
                        .push_back(crate::notifications::Update::Changed);
                }
            }
            ServerMessage::NotificationActivated { target } => {
                if self.observed_notifications.len() < 32 {
                    self.observed_notifications
                        .push_back(crate::notifications::Update::Activated(target));
                }
            }
            ServerMessage::AutomationProposalsChanged { repository } => {
                let update = crate::notifications::Update::AutomationProposalsChanged(repository);
                if !self.observed_notifications.contains(&update) {
                    self.observed_notifications.push_back(update);
                }
            }
            ServerMessage::AutomationsChanged => {
                let update = crate::notifications::Update::AutomationsChanged;
                if !self.observed_notifications.contains(&update) {
                    self.observed_notifications.push_back(update);
                }
            }
            ServerMessage::CommandsChanged => {
                let update = crate::notifications::Update::CommandsChanged;
                if !self.observed_notifications.contains(&update) {
                    self.observed_notifications.push_back(update);
                }
            }
            ServerMessage::CommandProposalsChanged => {
                let update = crate::notifications::Update::CommandProposalsChanged;
                if !self.observed_notifications.contains(&update) {
                    self.observed_notifications.push_back(update);
                }
            }
            ServerMessage::CommandRunConfirmation { run } => {
                if self.observed_notifications.len() < 32 {
                    self.observed_notifications
                        .push_back(crate::notifications::Update::CommandRunConfirmation(run));
                }
            }
            ServerMessage::WorkBoard { revision, board } => {
                if self
                    .observed_work
                    .as_ref()
                    .is_none_or(|(observed, _)| *observed < revision)
                {
                    self.observed_work = Some((revision, board));
                }
            }
            ServerMessage::DeviceStats { revision, stats } => {
                if self
                    .observed_device_stats
                    .is_none_or(|(observed, _)| observed < revision)
                {
                    self.observed_device_stats = Some((revision, stats));
                }
            }
            ServerMessage::ConversationPullRequests {
                revision,
                pull_requests,
                ..
            } => {
                if self
                    .observed_conversation
                    .as_ref()
                    .is_none_or(|(observed, _)| *observed < revision)
                {
                    self.observed_conversation = Some((revision, pull_requests));
                }
            }
            ServerMessage::ChatChanged { chat_id }
            | ServerMessage::ChatObserved { chat_id, .. }
            | ServerMessage::ChatActivity { chat_id, .. }
            | ServerMessage::ChatAccountUsage { chat_id, .. }
            | ServerMessage::ChatLimit { chat_id, .. }
            | ServerMessage::ChatAgentAddresses { chat_id, .. }
            | ServerMessage::ChatActiveModel { chat_id, .. }
            | ServerMessage::ChatSideAnswer { chat_id, .. }
            | ServerMessage::ChatSchedule { chat_id, .. }
                if self.attached_chats.contains(&chat_id) => {}
            ServerMessage::ChatQueueEnded { source, .. }
                if self.attached_chats.contains(&source.id) => {}
            ServerMessage::Redraw { terminal_id, .. }
            | ServerMessage::Snapshot { terminal_id, .. }
            | ServerMessage::TerminalObserved { terminal_id, .. }
            | ServerMessage::Event { terminal_id, .. }
            | ServerMessage::Synchronized { terminal_id, .. }
                if self.terminal_streams.contains(&terminal_id) => {}
            message => return Some(message),
        }
        None
    }

    fn read_envelope(&mut self) -> Result<ServerEnvelope, ControlError> {
        let timeout = self.stream.read_timeout().ok().flatten();
        read_server_frame_from(self.protocol, &mut self.stream)
            .map_err(|error| reply_error(error, timeout))?
            .ok_or(ControlError::ConnectionClosed)
    }

    fn read_envelope_before(
        &mut self,
        deadline: Option<Instant>,
        budget: Option<Duration>,
    ) -> Result<ServerEnvelope, ControlError> {
        let Some(deadline) = deadline else {
            return self.read_envelope();
        };
        read_server_frame_from(
            self.protocol,
            &mut DeadlineReader::new(&mut self.stream, deadline),
        )
        .map_err(|error| reply_error(error, budget))?
        .ok_or(ControlError::ConnectionClosed)
    }

    fn read_requested_envelope(
        &mut self,
        deadline: Option<Instant>,
        budget: Option<Duration>,
    ) -> Result<(ServerEnvelope, usize), ControlError> {
        #[cfg(feature = "ui")]
        if self.inventory_backlog.limit.is_some() || self.workspace_backlog.limit.is_some() {
            let protocol = self.protocol;
            let read_frame = |reader: &mut dyn io::Read, timeout| {
                // Count the bytes already read by the frame decoder, without
                // re-encoding any payload or changing the wire format.
                let mut reader = io::Read::take(reader, u64::MAX);
                let envelope = read_server_frame_from(protocol, &mut reader)
                    .map_err(|error| reply_error(error, timeout))?
                    .ok_or(ControlError::ConnectionClosed)?;
                Ok((envelope, (u64::MAX - reader.limit()) as usize))
            };
            return if let Some(deadline) = deadline {
                read_frame(&mut DeadlineReader::new(&mut self.stream, deadline), budget)
            } else {
                let timeout = self.stream.read_timeout().ok().flatten();
                read_frame(&mut self.stream, timeout)
            };
        }

        self.read_envelope_before(deadline, budget)
            .map(|envelope| (envelope, 0))
    }

    fn validate_pinned_envelope(&self, envelope: &ServerEnvelope) -> Result<(), ControlError> {
        self.validate_pinned_peer(envelope.version, &envelope.proof)
    }

    fn validate_pinned_peer(
        &self,
        protocol: u16,
        proof: &HostSessionProof,
    ) -> Result<(), ControlError> {
        if protocol != self.protocol {
            return Err(ControlError::UnsupportedVersion { actual: protocol });
        }
        if !proof.is_complete() {
            return Err(ControlError::IncompleteProof);
        }
        if *proof != self.proof {
            return Err(ControlError::ProofMismatch);
        }
        Ok(())
    }

    fn restore_read_timeout(&self) -> Result<(), ControlError> {
        self.stream
            .set_read_timeout(Some(io_timeout()))
            .map_err(ControlError::Configure)
    }
}

/// Writes a request as a daemon of `protocol` reads it, which is older than
/// this one when it is an update source.
fn write_frame_for<T: serde::Serialize>(
    protocol: u16,
    writer: &mut impl std::io::Write,
    value: &T,
) -> Result<(), crate::terminal_ipc::FrameError> {
    crate::terminal_ipc::encoding_for(protocol, || write_frame(writer, value))
}

/// Reads a daemon's message as a daemon of `protocol` encoded it, which is
/// older than this one when it is an update source.
fn read_frame_from<T: serde::de::DeserializeOwned>(
    protocol: u16,
    reader: &mut impl std::io::Read,
) -> Result<Option<T>, crate::terminal_ipc::FrameError> {
    crate::terminal_ipc::decoding_from(protocol, || read_frame(reader))
}

fn read_server_frame_from(
    protocol: u16,
    reader: &mut impl std::io::Read,
) -> Result<Option<ServerEnvelope>, FrameError> {
    let mut envelope: Option<ServerEnvelope> = read_frame_from(protocol, reader)?;
    if let Some(envelope) = &mut envelope
        && envelope.version == protocol
        && let ServerMessage::Error(error) = &mut envelope.message
    {
        error.adapt_legacy_refusal(protocol);
    }
    Ok(envelope)
}

/// How long a reply was awaited, as a person reads it: whole seconds, or a
/// tenth of a second under one. The budget is often what remained of a
/// deadline, such as 4.999918217 s of five, which reads as "5 s".
pub(crate) fn reply_budget(timeout: Duration) -> String {
    let seconds = timeout.as_secs_f64();
    if seconds >= 0.95 {
        format!("{seconds:.0} s")
    } else {
        format!("{seconds:.1} s")
    }
}

fn reply_error(error: FrameError, timeout: Option<Duration>) -> ControlError {
    if let Some(timeout) = timeout
        && matches!(&error, FrameError::Io(e) if matches!(e.kind(), io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock))
    {
        ControlError::ReplyTimeout { timeout, error }
    } else {
        ControlError::Frame(error)
    }
}
/// Whether `error` is a read or write that ran out of time, rather than a
/// connection the daemon ended or a reply it gave.
pub fn is_timeout_error(error: &ControlError) -> bool {
    matches!(
        error,
        ControlError::ReplyTimeout { .. } | ControlError::TerminalListTimeout
    ) || matches!(
        error,
        ControlError::Frame(FrameError::Io(error))
            if matches!(error.kind(), io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock)
    )
}

fn terminal_attachment_timed_out(error: &ControlError, deadline: Instant) -> bool {
    is_timeout_error(error)
        || matches!(
            error,
            ControlError::Connect(error)
                if error.kind() == io::ErrorKind::TimedOut && Instant::now() >= deadline
        )
}

fn poll_snapshot_until(
    deadline: Instant,
    now: impl Fn() -> Instant,
    mut request: impl FnMut() -> Result<Option<RenderedSnapshot>, ControlError>,
) -> Result<Option<RenderedSnapshot>, ControlError> {
    while now() < deadline {
        if let Some(snapshot) = request()? {
            return Ok(Some(snapshot));
        }
        let remaining = deadline.saturating_duration_since(now());
        if remaining.is_zero() {
            break;
        }
        thread::sleep(SNAPSHOT_RETRY_INTERVAL.min(remaining));
    }
    Ok(None)
}

fn response_from_message(message: ServerMessage) -> Result<ServerResponse, ControlError> {
    match message {
        ServerMessage::Response { response } => Ok(response),
        ServerMessage::Error(error) => Err(ControlError::Remote {
            code: error.code,
            message: error.message,
            retryable: error.retryable,
        }),
        message => Err(ControlError::UnexpectedMessage {
            expected: "a correlated response",
            actual: message_name(&message),
        }),
    }
}

fn message_targets(message: &ServerMessage, expected: TerminalId) -> bool {
    match message {
        ServerMessage::TerminalWorker { terminal_id, .. }
        | ServerMessage::Redraw { terminal_id, .. }
        | ServerMessage::Snapshot { terminal_id, .. }
        | ServerMessage::TerminalObserved { terminal_id, .. }
        | ServerMessage::Event { terminal_id, .. } => *terminal_id == expected,
        ServerMessage::Response { .. }
        | ServerMessage::Synchronized { .. }
        | ServerMessage::HostShuttingDown
        | ServerMessage::ChatChanged { .. }
        | ServerMessage::ChatObserved { .. }
        | ServerMessage::ChatActivity { .. }
        | ServerMessage::ChatQueueEnded { .. }
        | ServerMessage::TerminalCreated { .. }
        | ServerMessage::WorkspaceModelEdited { .. }
        | ServerMessage::ChatAccountUsage { .. }
        | ServerMessage::NotificationsChanged
        | ServerMessage::MobileChanged { .. }
        | ServerMessage::NotificationActivated { .. }
        | ServerMessage::WorkBoard { .. }
        | ServerMessage::DeviceStats { .. }
        | ServerMessage::ConversationPullRequests { .. }
        | ServerMessage::ChatLimit { .. }
        | ServerMessage::ChatAgentAddresses { .. }
        | ServerMessage::AutomationProposalsChanged { .. }
        | ServerMessage::AutomationsChanged
        | ServerMessage::CommandsChanged
        | ServerMessage::CommandProposalsChanged
        | ServerMessage::CommandRunConfirmation { .. }
        | ServerMessage::ChatActiveModel { .. }
        | ServerMessage::ChatSideAnswer { .. }
        | ServerMessage::ChatSchedule { .. }
        | ServerMessage::Error(_) => false,
    }
}

fn message_name(message: &ServerMessage) -> &'static str {
    match message {
        ServerMessage::TerminalWorker { .. } => "terminal_worker",
        ServerMessage::Response { .. } => "response",
        ServerMessage::Redraw { .. } => "redraw",
        ServerMessage::Snapshot { .. } => "snapshot",
        ServerMessage::Event { .. } => "event",
        ServerMessage::Synchronized { .. } => "synchronized",
        ServerMessage::HostShuttingDown => "host_shutting_down",
        ServerMessage::Error(_) => "error",
        ServerMessage::ChatChanged { .. } => "chat_changed",
        ServerMessage::ChatObserved { .. } => "chat_observed",
        ServerMessage::ChatActivity { .. } => "chat_activity",
        ServerMessage::TerminalObserved { .. } => "terminal_observed",
        ServerMessage::TerminalCreated { .. } => "terminal_created",
        ServerMessage::WorkspaceModelEdited { .. } => "workspace_model_edited",
        ServerMessage::ChatAccountUsage { .. } => "chat_account_usage",
        ServerMessage::ChatLimit { .. } => "chat_limit",
        ServerMessage::ChatAgentAddresses { .. } => "chat_agent_addresses",
        ServerMessage::ChatActiveModel { .. } => "chat_active_model",
        ServerMessage::ChatSideAnswer { .. } => "chat_side_answer",
        ServerMessage::ChatSchedule { .. } => "chat_schedule",
        ServerMessage::NotificationsChanged => "notifications_changed",
        ServerMessage::MobileChanged { .. } => "mobile_changed",
        ServerMessage::ChatQueueEnded { .. } => "chat_queue_ended",
        ServerMessage::NotificationActivated { .. } => "notification_activated",
        ServerMessage::WorkBoard { .. } => "work_board",
        ServerMessage::DeviceStats { .. } => "device_stats",
        ServerMessage::ConversationPullRequests { .. } => "conversation_pull_requests",
        ServerMessage::AutomationProposalsChanged { .. } => "automation_proposals_changed",
        ServerMessage::AutomationsChanged => "automations_changed",
        ServerMessage::CommandsChanged => "commands_changed",
        ServerMessage::CommandProposalsChanged => "command_proposals_changed",
        ServerMessage::CommandRunConfirmation { .. } => "command_run_confirmation",
    }
}

fn response_name(response: &ServerResponse) -> &'static str {
    match response {
        ServerResponse::TerminalRemovalBasis(_) => "terminal_removal_basis",
        ServerResponse::Automation(_) => "automation",
        ServerResponse::Command(_) => "command",
        ServerResponse::RetiredPermissionReviewer => "permission_reviewer",
        ServerResponse::Agent(_) => "agent",
        ServerResponse::Notifications { .. } => "notifications",
        ServerResponse::NotificationTest { .. } => "notification_test",
        ServerResponse::BuildInfo { .. } => "build_info",
        ServerResponse::Connected { .. } => "connected",
        ServerResponse::Listed { .. } => "listed",
        ServerResponse::ListedPage { .. } => "listed_page",
        ServerResponse::ResidentTerminals { .. } => "resident_terminals",
        ServerResponse::PaneMoved(_) => "pane_moved",
        ServerResponse::Spawned { .. } => "spawned",
        ServerResponse::TerminalIdsReserved(_) => "terminal_ids_reserved",
        ServerResponse::Browser(_) => "browser",
        ServerResponse::Attached { .. } => "attached",
        ServerResponse::Detached => "detached",
        ServerResponse::Accepted => "accepted",
        ServerResponse::Snapshot { .. } => "snapshot",
        ServerResponse::ShutdownAccepted => "shutdown_accepted",
        ServerResponse::ShutdownPreflight(_) => "shutdown_preflight",
        ServerResponse::UpgradeImpact(_) => "upgrade_impact",
        ServerResponse::ShutdownOutcome(_) => "shutdown_outcome",
        ServerResponse::ChatAttached { .. } => "chat_attached",
        ServerResponse::ChatSnapshot { .. } => "chat_snapshot",
        ServerResponse::ChatListed { .. } => "chat_listed",
        ServerResponse::ChatListedPage(_) => "chat_listed_page",
        ServerResponse::TerminalLineage(_) => "terminal_lineage",
        ServerResponse::ChatCapacity { .. } => "chat_capacity",
        ServerResponse::ChatReleaseInspected { .. } => "chat_release_inspected",
        ServerResponse::ChatLostProcesses { .. } => "chat_lost_processes",
        ServerResponse::ChatReleased { .. } => "chat_released",
        ServerResponse::ChatClosed { .. } => "chat_closed",
        ServerResponse::ChatCloseOutcome(_) => "chat_close_outcome",
        ServerResponse::ChatTerminal { .. } => "chat_terminal",
        ServerResponse::ChatPreviewed { .. } => "chat_previewed",
        ServerResponse::ChatCandidates { .. } => "chat_candidates",
        ServerResponse::TerminalCloseChecked { .. } => "terminal_close_checked",
        ServerResponse::AgentActivity { .. } => "agent_activity",
        ServerResponse::UpgradePrepared { .. } => "upgrade_prepared",
        ServerResponse::UpgradeChatResolved { .. } => "upgrade_chat_resolved",
        ServerResponse::WorkspaceModel { .. } => "workspace_model",
        ServerResponse::WorkspaceView { .. } => "workspace_view",
        ServerResponse::WorkspaceSnapshot { .. } => "workspace_snapshot",
        ServerResponse::WorkspaceEdit(_) => "workspace_edit",
        ServerResponse::WorkspaceMetadata(_) => "workspace_metadata",
        ServerResponse::ChatResumePrepared { .. } => "chat_resume_prepared",
        ServerResponse::ChatResumePreparedWithQueue { .. } => "chat_resume_prepared_with_queue",
        ServerResponse::ChatQueueRecipientScope { .. } => "chat_queue_recipient_scope",
        ServerResponse::ChatExitedQueuePage { .. } => "chat_exited_queue_page",
        ServerResponse::ChatExitedQueue { .. } => "chat_exited_queue",
        ServerResponse::DeviceStats { .. } => "device_stats",
        ServerResponse::MobileBridges { .. } => "mobile_bridges",
        ServerResponse::ChatUpdate { .. } => "chat_update",
        ServerResponse::ChatFileChanges { .. } => "chat_file_changes",
        ServerResponse::ChatFileChangePatches { .. } => "chat_file_change_patches",
        ServerResponse::ChatTextCopy { .. } => "chat_text_copy",
        ServerResponse::Work(_) => "work",
        ServerResponse::RetiredChannelWork => "channel_work",
        ServerResponse::StartupState(_) => "startup_state",
        ServerResponse::DaemonStatus(_) => "daemon_status",
        ServerResponse::Candidates(_) => "candidates",
        ServerResponse::ChatLocalDraftReplaced(_) => "chat_local_draft_replaced",
        ServerResponse::Renamed(_) => "renamed",
        ServerResponse::DeviceOperation { .. } => "device_operation",
        ServerResponse::DeviceTrust(_) => "device_trust",
        ServerResponse::PeerChallenge { .. } => "peer_challenge",
        ServerResponse::PeerAuthenticated { .. } => "peer_authenticated",
        ServerResponse::DeviceProof { .. } => "device_proof",
        ServerResponse::ProviderStatus(_) => "provider_status",
    }
}

pub fn unexpected_response(expected: &'static str, response: &ServerResponse) -> ControlError {
    ControlError::UnexpectedResponse {
        expected,
        actual: response_name(response),
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct RenderedSnapshot {
    pub terminal_id: TerminalId,
    pub generation: u64,
    pub columns: u16,
    pub rows: u16,
    pub text: String,
    pub lines: Vec<String>,
}

impl RenderedSnapshot {
    /// The CLI always asks for a full repaint (`after_generation: 0`), so the
    /// response carries all rows without an earlier snapshot. A delta is a
    /// protocol violation the caller must report.
    fn from_snapshot(
        terminal_id: TerminalId,
        snapshot: TerminalSnapshot,
    ) -> Result<Self, ControlError> {
        let generation = snapshot.generation;
        let columns = snapshot.columns;
        let rows = snapshot.rows;
        let crate::terminal_ipc::SnapshotContent::Full { lines } = snapshot.content else {
            return Err(ControlError::IncrementalSnapshot);
        };
        let lines = lines
            .iter()
            .map(|row| {
                row.cells
                    .iter()
                    .map(|cell| cell.text.as_str())
                    .collect::<String>()
                    .trim_end()
                    .to_owned()
            })
            .collect::<Vec<_>>();
        let text = lines.join("\n");
        Ok(Self {
            terminal_id,
            generation,
            columns,
            rows,
            text,
            lines,
        })
    }
}

static NO_START: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn daemon_autostart_disabled() -> bool {
    NO_START.load(std::sync::atomic::Ordering::Relaxed)
        || std::env::var("CAGENTS_NO_START")
            .is_ok_and(|value| matches!(value.to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
}
/// Scoped `--no-start` policy for callers that dispatch a command through the client.
pub struct StartPolicy(bool);

impl StartPolicy {
    #[must_use = "the prior policy is restored when this guard drops"]
    pub fn apply(no_start: bool) -> Self {
        Self(NO_START.swap(no_start, std::sync::atomic::Ordering::Relaxed))
    }
}
impl Drop for StartPolicy {
    fn drop(&mut self) {
        NO_START.store(self.0, std::sync::atomic::Ordering::Relaxed);
    }
}

/// What the tray and the stop confirmation say when the daemon refused a
/// stop, or the count before it, because it was busy: nothing was stopped
/// and the same stop may be asked again.
pub const STOP_REFUSED_BUSY: &str = "The cagents daemon was busy finishing another operation, so nothing was stopped. Try again in a moment.";

/// One plain line about a shutdown outcome, for the tray menu and the stop
/// confirmation, which have room for a sentence rather than the CLI's full
/// account of what was and was not requested.
pub fn shutdown_outcome_summary(outcome: &ShutdownOutcome) -> String {
    let sessions = |count: u64| match count {
        1 => "1 hosted session".to_owned(),
        count => format!("{count} hosted sessions"),
    };
    match *outcome {
        ShutdownOutcome::Accepted {
            live_terminals_before: 0,
            ..
        } => "Stopping the daemon…".into(),
        ShutdownOutcome::Accepted {
            live_terminals_before,
            ..
        } => format!("Stopping… {} will close", sessions(live_terminals_before)),
        ShutdownOutcome::EmptyRequired { current_count }
        | ShutdownOutcome::ConfirmationRequired { current_count } => {
            format!("Stop needs confirmation: {} open", sessions(current_count))
        }
        ShutdownOutcome::InventoryChanged { current_count } => format!(
            "Not stopped: hosted sessions or background tasks changed ({} sessions now). Refresh and try again.",
            current_count
        ),
        ShutdownOutcome::Expired => "Not stopped: the confirmation expired. Try again.".into(),
        ShutdownOutcome::DaemonRestarted => "Not stopped: the daemon restarted. Try again.".into(),
        ShutdownOutcome::InvalidCapability => {
            "Not stopped: the confirmation was not accepted. Try again.".into()
        }
        ShutdownOutcome::AlreadyShuttingDown => "The daemon is already stopping…".into(),
    }
}

/// What the stop confirmation reports to the tray that opened it, as one JSON
/// line on its stdout; the tray words it, rather than showing that text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum StopReport {
    Cancelled,
    Finished { outcome: ShutdownOutcome },
    Failed { error: String },
}

/// The shared project key for the repository containing `directory`, asked of
/// Git itself.
///
/// `--git-common-dir` and nothing else. A project's identity in the window is
/// `ProjectState.repository`, which the repository loader fills from the same
/// query, so asking Git the same question here makes the two representations
/// coincide by construction rather than by a fixup. The alternatives are both
/// wrong: `--show-toplevel` is the work tree rather than the repository, and
/// `--absolute-git-dir` answers `<root>/.git/worktrees/<name>` inside a linked
/// worktree, so the same project would get one key per worktree the CLI
/// happened to be invoked from. The common directory is the one form that is
/// identical from the work tree root, from a subdirectory, from a linked
/// worktree and from inside the Git directory itself. `repository_git_contract`
/// holds the two derivations to each other, because a key that agrees with the
/// window only by inspection is a key that will drift.
///
/// Public so that contract can be stated against the real `git` rather than
/// against a copy of this logic.
/// The crate's own repository helpers are `ui`-gated - the shipped `cagents`
/// binary has no Git library in its dependency graph at all - and adding one for
/// a single query would be a dependency for a question the `git` on the user's
/// path already answers, with the user's own configuration applied.
pub fn repository_key(directory: &Path) -> Result<PathBuf, String> {
    // Checked before spawning, because `current_dir` on a path that is not
    // there fails as a spawn error and would be reported as a broken `git`
    // install - sending the user to look at the wrong thing entirely.
    if !directory.is_dir() {
        return Err(format!("`{}` is not a directory", directory.display()));
    }
    let output = Command::new("git")
        .args(["rev-parse", "--path-format=absolute", "--git-common-dir"])
        .current_dir(directory)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .map_err(|error| format!("could not run git: {error}"))?;
    if !output.status.success() {
        // Named without a hint about which argument to correct: the same
        // derivation serves `channel --repository` and a positional `project`
        // path, and a hint that names the wrong one is worse than none.
        return Err(format!(
            "`{}` is not inside a Git repository",
            directory.display()
        ));
    }
    let key = String::from_utf8(output.stdout)
        .map_err(|_| "git reported a repository path that is not valid UTF-8".to_owned())?;
    let key = key.trim_end();
    if key.is_empty() {
        return Err("git reported an empty repository path".to_owned());
    }
    // Canonicalized here rather than by the caller, so the public derivation is
    // the whole key and nothing is left for a producer to remember to do.
    canonical_repository(Path::new(key))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{BootId, HostIncarnation, HostSessionId, LaunchRecipe, TerminalContinuity};
    use std::{collections::BTreeMap, io::Write};

    /// A client reads an update source's frames as that source wrote them,
    /// and leaves its decode scope however the read ends.
    #[test]
    fn a_source_frame_is_read_in_its_protocol_and_the_scope_always_ends() {
        use crate::chat::{ChangeKind, FileChange, LineOrigin};
        use crate::terminal_ipc::{PATCH_LINE_ORIGIN, decoding_before, write_frame};
        let older = PATCH_LINE_ORIGIN - 1;
        let mut frame = Vec::new();
        write_frame(&mut frame, &("a.rs", ChangeKind::Updated, "+b\n")).unwrap();
        let read = super::read_frame_from::<FileChange>(older, &mut frame.as_slice())
            .unwrap()
            .unwrap();
        assert_eq!(read.lines, LineOrigin::Excerpt);
        assert!(!decoding_before(PATCH_LINE_ORIGIN));
        // A frame cut short fails partway through decoding it.
        let cut = &frame[..frame.len() - 1];
        assert!(super::read_frame_from::<FileChange>(older, &mut &cut[..]).is_err());
        assert!(!decoding_before(PATCH_LINE_ORIGIN));
        let mut garbage = Vec::new();
        write_frame(&mut garbage, &[0xffu8; 3]).unwrap();
        assert!(super::read_frame_from::<FileChange>(older, &mut garbage.as_slice()).is_err());
        assert!(!decoding_before(PATCH_LINE_ORIGIN));
    }

    /// A client writes its requests to an update source as that source reads
    /// them, and to a current daemon in full.
    #[test]
    fn a_request_is_written_in_the_sources_protocol() {
        use crate::chat::Launch;
        use crate::terminal_ipc::{DRAFT_MODEL_IN_LAUNCH, PROTOCOL_VERSION, read_frame};
        let launch = Launch {
            provider: crate::agent::Provider::Codex,
            recipe: crate::model::LaunchRecipe {
                program: "codex".into(),
                arguments: Vec::new(),
                working_directory: "/work".into(),
                environment: Default::default(),
                unset_environment: Default::default(),
            },
            session_id: None,
            draft_model: Some(Box::new(crate::model::ChatDraftModel {
                session: crate::model::TerminalId::new(),
                provider: crate::agent::Provider::Codex,
                model: Some("gpt".into()),
                reasoning: None,
            })),
        };
        let older = DRAFT_MODEL_IN_LAUNCH - 1;
        let mut frame = Vec::new();
        super::write_frame_for(older, &mut frame, &launch).unwrap();
        let read: Launch = super::read_frame_from(older, &mut frame.as_slice())
            .unwrap()
            .unwrap();
        assert_eq!(read.draft_model, None);
        assert_eq!(read.recipe, launch.recipe);
        let mut frame = Vec::new();
        super::write_frame_for(PROTOCOL_VERSION, &mut frame, &launch).unwrap();
        let read: Launch = read_frame(&mut frame.as_slice()).unwrap().unwrap();
        assert_eq!(read, launch);
    }

    #[test]
    fn a_reply_timeout_reads_as_the_budget_it_was_given() {
        use std::time::Duration;
        let timeout = |budget| ControlError::ReplyTimeout {
            timeout: budget,
            error: super::FrameError::Io(std::io::ErrorKind::TimedOut.into()),
        };
        // What remained of a five second deadline.
        assert_eq!(
            timeout(Duration::from_nanos(4_999_918_217)).to_string(),
            "the daemon did not answer within 5 s"
        );
        assert_eq!(
            timeout(Duration::from_secs(30)).to_string(),
            "the daemon did not answer within 30 s"
        );
        assert_eq!(
            timeout(Duration::from_millis(250)).to_string(),
            "the daemon did not answer within 0.2 s"
        );
    }

    #[test]
    fn require_empty_is_one_guarded_request_and_never_a_list_then_force() {
        let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
        let peer_proof = proof("session", "boot", "incarnation");
        let server = thread::spawn(move || {
            let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            write_frame(
                &mut server_stream,
                &connected_envelope(1, peer_proof.clone(), peer_proof.clone()),
            )
            .unwrap();
            let request: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            assert_eq!(
                request.request,
                ClientRequest::ShutdownV1 {
                    version: SHUTDOWN_VERSION,
                    operation: ShutdownOperation::Stop {
                        require_empty: true,
                        expected_generation: Some(9)
                    },
                }
            );
            write_frame(
                &mut server_stream,
                &ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: Some(request.request_id),
                    proof: peer_proof,
                    message: ServerMessage::Response {
                        response: ServerResponse::ShutdownOutcome(ShutdownOutcome::EmptyRequired {
                            current_count: 1,
                        }),
                    },
                },
            )
            .unwrap();
            assert!(
                read_frame::<ClientEnvelope>(&mut server_stream)
                    .unwrap()
                    .is_none()
            );
        });
        let mut client = ControlClient::from_stream(client_stream).unwrap();
        assert_eq!(
            client.shutdown_with_policy(true, Some(9)).unwrap(),
            ShutdownOutcome::EmptyRequired { current_count: 1 }
        );
        drop(client);
        server.join().unwrap();
    }

    #[test]
    fn update_source_confirm_preserves_every_shutdown_outcome() {
        for protocol in crate::update::source::protocols() {
            let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
            let pinned = proof("source", "boot", "incarnation");
            let capability = ShutdownCapability {
                proof: pinned.clone(),
                token: "reviewed-inventory".into(),
                inventory_generation: 9,
                live_terminals: 2,
                background_subagents: 0,
                background_identity: String::new(),
                expires_at_unix_ms: i64::MAX,
            };
            let outcomes = vec![
                ShutdownOutcome::InventoryChanged { current_count: 3 },
                ShutdownOutcome::Expired,
                ShutdownOutcome::InvalidCapability,
                ShutdownOutcome::AlreadyShuttingDown,
                ShutdownOutcome::DaemonRestarted,
                ShutdownOutcome::EmptyRequired { current_count: 2 },
                ShutdownOutcome::ConfirmationRequired { current_count: 2 },
                ShutdownOutcome::Accepted {
                    live_terminals_before: 2,
                    termination_requested: true,
                },
            ];
            let responses = outcomes.clone();
            let expected_capability = capability.clone();
            let server = thread::spawn(move || {
                let connect: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
                assert_eq!(connect.version, protocol);
                let mut connected = connected_envelope(1, pinned.clone(), pinned.clone());
                connected.version = protocol;
                write_frame(&mut server_stream, &connected).unwrap();
                for outcome in responses {
                    let request: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
                    assert_eq!(request.version, protocol);
                    assert_eq!(
                        request.request,
                        ClientRequest::ShutdownV1 {
                            version: SHUTDOWN_VERSION,
                            operation: ShutdownOperation::Confirm {
                                capability: expected_capability.clone(),
                            },
                        }
                    );
                    write_frame(
                        &mut server_stream,
                        &ServerEnvelope {
                            version: protocol,
                            request_id: Some(request.request_id),
                            proof: pinned.clone(),
                            message: ServerMessage::Response {
                                response: ServerResponse::ShutdownOutcome(outcome),
                            },
                        },
                    )
                    .unwrap();
                }
            });
            let mut client = ControlClient::from_stream_at_source_protocol(
                client_stream,
                Instant::now() + Duration::from_secs(5),
                protocol,
            )
            .unwrap();
            for outcome in outcomes {
                assert_eq!(
                    client.confirm_shutdown(capability.clone()).unwrap(),
                    outcome
                );
            }
            server.join().unwrap();
        }
    }

    mod handshake_deadline_tests {
        include!("control/handshake_deadline_tests.rs");
    }

    fn saturated_control_listener(
        path: &Path,
    ) -> (std::os::unix::net::UnixListener, Vec<UnixStream>) {
        let listener = crate::descriptor::bind(path).unwrap();
        assert_eq!(
            unsafe { libc::listen(listener.as_raw_fd(), crate::descriptor::ONE_PENDING_BACKLOG) },
            0
        );
        let pending = vec![connect_control_socket(path, Duration::from_millis(100)).unwrap()];
        (listener, pending)
    }

    #[test]
    fn control_socket_backlog_pressure_times_out_without_replacing_the_endpoint() {
        use std::os::unix::fs::MetadataExt;
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("daemon.sock");
        let (_listener, _pending) = saturated_control_listener(&path);
        let before = std::fs::symlink_metadata(&path).unwrap();
        let start = Instant::now();
        let error = connect_control_socket(&path, Duration::from_millis(50)).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(start.elapsed() >= Duration::from_millis(50));
        assert!(start.elapsed() < Duration::from_secs(2));
        let after = std::fs::symlink_metadata(&path).unwrap();
        assert_eq!((after.dev(), after.ino()), (before.dev(), before.ino()));
    }

    #[test]
    fn control_socket_retry_connects_and_handshakes_when_the_backlog_drains() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("daemon.sock");
        let (listener, pending) = saturated_control_listener(&path);
        let expected = proof("backlog-session", "backlog-boot", "backlog-incarnation");
        let response_proof = expected.clone();
        let server = thread::spawn(move || {
            thread::sleep(Duration::from_millis(40));
            let accept = || {
                let mut poll = libc::pollfd {
                    fd: listener.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                assert_eq!(
                    unsafe { libc::poll(&mut poll, 1, 2000) },
                    1,
                    "owned fixture connection must arrive"
                );
                crate::descriptor::accept(&listener).unwrap()
            };
            for _ in 0..pending.len() {
                drop(accept());
            }
            let (mut stream, _) = accept();
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let request: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
            assert!(matches!(request.request, ClientRequest::Connect { .. }));
            write_frame(
                &mut stream,
                &connected_envelope(request.request_id, response_proof.clone(), response_proof),
            )
            .unwrap();
        });
        let client = ControlClient::connect(&path).unwrap();
        assert_eq!(client.proof(), &expected);
        assert_eq!(client.stream.read_timeout().unwrap(), Some(IO_TIMEOUT));
        assert_eq!(client.stream.write_timeout().unwrap(), Some(IO_TIMEOUT));
        drop(client);
        server.join().unwrap();
    }

    #[test]
    #[cfg_attr(
        not(target_os = "linux"),
        ignore = "Darwin cannot shut down a listener another descriptor still holds"
    )]
    fn control_socket_connection_preserves_missing_and_refused_error_classification() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("daemon.sock");
        assert_eq!(
            connect_control_socket(&path, Duration::from_secs(1))
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotFound
        );
        let listener = crate::descriptor::bind(&path).unwrap();
        // A forked child can retain this socket description until it execs.
        // Keep that interleaving present while checking the refused endpoint.
        let inherited_listener = listener.try_clone().unwrap();
        crate::daemon::shut_down_test_listener(listener);
        assert_eq!(
            connect_control_socket(&path, Duration::from_secs(1))
                .unwrap_err()
                .kind(),
            io::ErrorKind::ConnectionRefused
        );
        drop(inherited_listener);
    }

    fn proof(session: &str, boot: &str, incarnation: &str) -> HostSessionProof {
        HostSessionProof {
            host_session_id: HostSessionId::new(session),
            boot_id: BootId::new(boot),
            host_incarnation: HostIncarnation::new(incarnation),
        }
    }

    fn connected_envelope(
        request_id: u64,
        envelope_proof: HostSessionProof,
        response_proof: HostSessionProof,
    ) -> ServerEnvelope {
        ServerEnvelope {
            version: PROTOCOL_VERSION,
            request_id: Some(request_id),
            proof: envelope_proof,
            message: ServerMessage::Response {
                response: ServerResponse::Connected {
                    proof: response_proof,
                    resumed: Vec::new(),
                },
            },
        }
    }

    #[test]
    fn warm_startup_handshake_skips_deadline_estimation() {
        let (client, mut server) = UnixStream::pair().unwrap();
        let pinned = proof("session", "boot", "incarnation");
        write_frame(
            &mut server,
            &connected_envelope(1, pinned.clone(), pinned.clone()),
        )
        .unwrap();

        let client = ControlClient::from_stream_with_startup_deadline(client, || {
            panic!("a warm hello must not read the upgrade checkpoint")
        })
        .unwrap();
        assert_eq!(client.proof(), &pinned);
        let request: ClientEnvelope = read_frame(&mut server).unwrap().unwrap();
        assert!(matches!(request.request, ClientRequest::Connect { .. }));
    }
    /// A connection kept across a wait stops reading as quiet once its daemon
    /// announces its shutdown or closes it, without asking it anything.
    #[test]
    fn a_kept_connection_is_quiet_only_while_its_daemon_serves_it() {
        fn handshaken() -> (ControlClient, UnixStream) {
            let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
            let server = thread::spawn(move || {
                let connect: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
                let proof = proof("session", "boot", "incarnation");
                write_frame(
                    &mut server_stream,
                    &connected_envelope(connect.request_id, proof.clone(), proof),
                )
                .unwrap();
                server_stream
            });
            let client = ControlClient::from_stream(client_stream).unwrap();
            (client, server.join().unwrap())
        }

        // An ordinary exit queues its shutdown notice and closes only once
        // that is delivered, so the connection is still open meanwhile.
        let (client, mut server_stream) = handshaken();
        assert!(client.is_quiet(), "a serving daemon keeps it quiet");
        write_frame(
            &mut server_stream,
            &ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: None,
                proof: proof("session", "boot", "incarnation"),
                message: ServerMessage::HostShuttingDown,
            },
        )
        .unwrap();
        assert!(!client.is_quiet(), "a shutting-down daemon");
        server_stream.shutdown(std::net::Shutdown::Both).unwrap();
        assert!(!client.is_quiet(), "a daemon that exited after its notice");

        // A crash closes the connection with nothing said. Shut the socket
        // itself down: a test process forking concurrently can briefly hold
        // a duplicate of the descriptor, which would keep a bare drop from
        // closing the connection.
        let (client, server_stream) = handshaken();
        assert!(client.is_quiet());
        server_stream.shutdown(std::net::Shutdown::Both).unwrap();
        drop(server_stream);
        assert!(!client.is_quiet(), "a crashed daemon");
    }

    #[test]
    fn handshake_pins_complete_matching_proof_and_correlates_requests() {
        let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
        let expected = proof("session", "boot", "incarnation");
        let server_proof = expected.clone();
        let server = thread::spawn(move || {
            let connect: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            assert_eq!(connect.version, PROTOCOL_VERSION);
            assert_eq!(connect.request_id, 1);
            assert_eq!(connect.proof, None);
            assert!(matches!(
                connect.request,
                ClientRequest::Connect {
                    expected_host: None,
                    ref resume
                } if resume.is_empty()
            ));
            write_frame(
                &mut server_stream,
                &connected_envelope(1, server_proof.clone(), server_proof.clone()),
            )
            .unwrap();

            let list: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            assert_eq!(list.request_id, 2);
            assert_eq!(list.proof.as_ref(), Some(&server_proof));
            assert_eq!(list.request, ClientRequest::ListPage { after: None });
            write_frame(
                &mut server_stream,
                &ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: Some(2),
                    proof: server_proof,
                    message: ServerMessage::Response {
                        response: ServerResponse::ListedPage {
                            terminals: Vec::new(),
                            complete: true,
                        },
                    },
                },
            )
            .unwrap();
        });

        let mut client = ControlClient::from_stream(client_stream).unwrap();
        assert_eq!(client.proof(), &expected);
        assert!(client.list().unwrap().is_empty());
        server.join().unwrap();
    }

    #[test]
    fn listing_reads_each_page_after_the_last_and_refuses_one_that_does_not_advance() {
        let recipe = || LaunchRecipe {
            program: "/bin/sh".into(),
            arguments: Vec::new(),
            working_directory: "/".into(),
            environment: BTreeMap::new(),
            unset_environment: Default::default(),
        };
        let mut terminals = (0..3)
            .map(|_| TerminalDescriptor::relaunchable(TerminalId::new(), recipe(), None))
            .collect::<Vec<_>>();
        terminals.sort_by_key(|terminal| terminal.session.id);
        let id = |index: usize| terminals[index].session.id;
        // Each case: the pages the daemon answers with, the `after` it must be
        // asked for each, and what the listing then returns.
        let cases = [
            (
                vec![
                    (vec![terminals[0].clone(), terminals[1].clone()], false),
                    (vec![terminals[2].clone()], true),
                ],
                vec![None, Some(id(1))],
                Some(terminals.clone()),
            ),
            // An empty page that claims more follows would never end.
            (
                vec![(vec![terminals[0].clone()], false), (Vec::new(), false)],
                vec![None, Some(id(0))],
                None,
            ),
            // So would a page that goes back to an identity already read.
            (
                vec![
                    (vec![terminals[1].clone()], false),
                    (vec![terminals[0].clone()], true),
                ],
                vec![None, Some(id(1))],
                None,
            ),
        ];
        for (pages, expected_after, listed) in cases {
            let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
            let pinned = proof("session", "boot", "incarnation");
            let server_proof = pinned.clone();
            let server = thread::spawn(move || {
                let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
                write_frame(
                    &mut server_stream,
                    &connected_envelope(1, server_proof.clone(), server_proof.clone()),
                )
                .unwrap();
                let mut asked = Vec::new();
                for (terminals, complete) in pages {
                    let page: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
                    let ClientRequest::ListPage { after } = page.request else {
                        panic!("expected a page request, got {:?}", page.request);
                    };
                    asked.push(after);
                    write_frame(
                        &mut server_stream,
                        &ServerEnvelope {
                            version: PROTOCOL_VERSION,
                            request_id: Some(page.request_id),
                            proof: server_proof.clone(),
                            message: ServerMessage::Response {
                                response: ServerResponse::ListedPage {
                                    terminals,
                                    complete,
                                },
                            },
                        },
                    )
                    .unwrap();
                }
                asked
            });
            let mut client = ControlClient::from_stream(client_stream).unwrap();
            match (client.list(), listed) {
                (Ok(inventory), Some(expected)) => assert_eq!(inventory, expected),
                (Err(ControlError::StalledListPage), None) => {}
                (result, expected) => panic!("listed {result:?}, expected {expected:?}"),
            }
            assert_eq!(server.join().unwrap(), expected_after);
        }
    }

    #[test]
    fn listing_restarts_after_an_inventory_change_and_discards_partial_rows() {
        let id = TerminalId::new();
        let terminal =
            TerminalDescriptor::relaunchable(id, LaunchRecipe::shell("/".into()).unwrap(), None);
        for recovers in [true, false] {
            let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
            let pinned = proof("session", "boot", "incarnation");
            let terminal = terminal.clone();
            thread::scope(|scope| {
                scope.spawn(move || {
                    let handshake: ClientEnvelope =
                        read_frame(&mut server_stream).unwrap().unwrap();
                    write_frame(
                        &mut server_stream,
                        &connected_envelope(handshake.request_id, pinned.clone(), pinned.clone()),
                    )
                    .unwrap();
                    let answer = |stream: &mut UnixStream, after, message| {
                        let request: ClientEnvelope = read_frame(stream).unwrap().unwrap();
                        assert_eq!(request.request, ClientRequest::ListPage { after });
                        write_frame(
                            stream,
                            &ServerEnvelope {
                                version: PROTOCOL_VERSION,
                                request_id: Some(request.request_id),
                                proof: pinned.clone(),
                                message,
                            },
                        )
                        .unwrap();
                    };
                    for _ in 0..if recovers { 1 } else { 3 } {
                        answer(
                            &mut server_stream,
                            None,
                            ServerMessage::Response {
                                response: ServerResponse::ListedPage {
                                    terminals: vec![terminal.clone()],
                                    complete: false,
                                },
                            },
                        );
                        answer(
                            &mut server_stream,
                            Some(id),
                            ServerMessage::Error(ProtocolError::new(
                                ProtocolErrorCode::NotAdmitted,
                                crate::terminal_ipc::TERMINAL_INVENTORY_CHANGED,
                                true,
                            )),
                        );
                    }
                    if recovers {
                        answer(
                            &mut server_stream,
                            None,
                            ServerMessage::Response {
                                response: ServerResponse::ListedPage {
                                    terminals: Vec::new(),
                                    complete: true,
                                },
                            },
                        );
                    }
                });
                let mut client = ControlClient::from_stream(client_stream).unwrap();
                if recovers {
                    assert!(client.list().unwrap().is_empty());
                } else {
                    assert!(matches!(
                        client.list(),
                        Err(ControlError::Remote {
                            code: ProtocolErrorCode::NotAdmitted,
                            ..
                        }),
                    ));
                }
            });
        }
    }

    #[test]
    fn listing_spends_the_same_deadline_across_a_restart() {
        let (client, mut server) = UnixStream::pair().unwrap();
        let pinned = proof("session", "boot", "incarnation");
        let root = tempfile::tempdir().unwrap();
        let terminal_id = TerminalId::new();
        let terminal = TerminalDescriptor::relaunchable(
            terminal_id,
            LaunchRecipe::shell(root.path().canonicalize().unwrap()).unwrap(),
            None,
        );
        thread::scope(|scope| {
            let (result_sent, result_observed) = std::sync::mpsc::channel();
            let peer = scope.spawn(move || {
                let request: ClientEnvelope = read_frame(&mut server).unwrap().unwrap();
                write_frame(
                    &mut server,
                    &connected_envelope(request.request_id, pinned.clone(), pinned.clone()),
                )
                .unwrap();
                let page: ClientEnvelope = read_frame(&mut server).unwrap().unwrap();
                assert_eq!(page.request, ClientRequest::ListPage { after: None });
                write_frame(
                    &mut server,
                    &ServerEnvelope {
                        version: PROTOCOL_VERSION,
                        request_id: Some(page.request_id),
                        proof: pinned.clone(),
                        message: ServerMessage::Response {
                            response: ServerResponse::ListedPage {
                                terminals: vec![terminal],
                                complete: false,
                            },
                        },
                    },
                )
                .unwrap();
                let page: ClientEnvelope = read_frame(&mut server).unwrap().unwrap();
                assert_eq!(
                    page.request,
                    ClientRequest::ListPage {
                        after: Some(terminal_id)
                    }
                );
                write_frame(
                    &mut server,
                    &ServerEnvelope {
                        version: PROTOCOL_VERSION,
                        request_id: Some(page.request_id),
                        proof: pinned,
                        message: ServerMessage::Error(ProtocolError::new(
                            ProtocolErrorCode::NotAdmitted,
                            crate::terminal_ipc::TERMINAL_INVENTORY_CHANGED,
                            true,
                        )),
                    },
                )
                .unwrap();
                let restarted: ClientEnvelope = read_frame(&mut server).unwrap().unwrap();
                assert_eq!(restarted.request, ClientRequest::ListPage { after: None });
                // The retry spends what remains of the original budget.
                result_observed
                    .recv_timeout(Duration::from_secs(4))
                    .unwrap();
            });
            let mut client = ControlClient::from_stream(client).unwrap();
            let budget = Duration::from_secs(2);
            let result = client.list_until(Instant::now() + budget);
            result_sent.send(()).unwrap();
            drop(client);
            peer.join().unwrap();
            assert!(
                matches!(result, Err(ControlError::TerminalListTimeout)),
                "{result:?}"
            );
        });
    }

    #[test]
    fn update_source_client_speaks_and_requires_the_sources_own_protocol() {
        for source in crate::update::source::protocols() {
            if source == PROTOCOL_VERSION {
                continue;
            }
            for answered in [source, PROTOCOL_VERSION] {
                let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
                let expected = proof("session", "boot", "incarnation");
                let server_proof = expected.clone();
                let server = thread::spawn(move || {
                    let connect: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
                    assert_eq!(connect.version, source);
                    let mut connected =
                        connected_envelope(1, server_proof.clone(), server_proof.clone());
                    connected.version = answered;
                    write_frame(&mut server_stream, &connected).unwrap();
                    if answered != source {
                        return;
                    }
                    let list: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
                    assert_eq!(list.version, source);
                    // A source from protocol 190 on lists in pages.
                    let paged = source >= crate::terminal_ipc::LIST_PAGES_PROTOCOL;
                    assert_eq!(
                        list.request,
                        if paged {
                            ClientRequest::ListPage { after: None }
                        } else {
                            ClientRequest::List
                        }
                    );
                    for version in [source, PROTOCOL_VERSION] {
                        let response = if paged {
                            ServerResponse::ListedPage {
                                terminals: Vec::new(),
                                complete: true,
                            }
                        } else {
                            ServerResponse::Listed {
                                terminals: Vec::new(),
                            }
                        };
                        write_frame(
                            &mut server_stream,
                            &ServerEnvelope {
                                version,
                                request_id: Some(list.request_id),
                                proof: server_proof.clone(),
                                message: ServerMessage::Response { response },
                            },
                        )
                        .unwrap();
                        if version == source {
                            let _: ClientEnvelope =
                                read_frame(&mut server_stream).unwrap().unwrap();
                        }
                    }
                });
                let deadline = Instant::now() + Duration::from_secs(5);
                let client =
                    ControlClient::from_stream_at_source_protocol(client_stream, deadline, source);
                if answered != source {
                    // A source that answers in another number is not the source
                    // the update authenticated.
                    assert!(matches!(
                        client,
                        Err(ControlError::UnsupportedVersion { actual }) if actual == answered
                    ));
                } else {
                    let mut client = client.unwrap();
                    assert_eq!(client.protocol(), source);
                    assert_eq!(client.proof(), &expected);
                    assert!(client.list().unwrap().is_empty());
                    assert!(matches!(
                        client.list(),
                        Err(ControlError::UnsupportedVersion { actual }) if actual == PROTOCOL_VERSION
                    ));
                }
                server.join().unwrap();
            }
        }
    }

    #[test]
    fn update_source_client_refuses_unlisted_protocols_before_handshake() {
        for protocol in [0, 77, 119, 127, PROTOCOL_VERSION + 1, u16::MAX] {
            let (client, _server) = UnixStream::pair().unwrap();
            assert!(matches!(ControlClient::from_stream_at_source_protocol(
                client, Instant::now() + Duration::from_secs(5), protocol),
                Err(ControlError::UnsupportedVersion { actual }) if actual == protocol));
        }
    }

    #[test]
    fn handshake_rejects_versions_incomplete_proofs_mismatches_and_streaming() {
        let cases = [
            connected_envelope(
                1,
                proof("session", "boot", "incarnation"),
                proof("session", "boot", "incarnation"),
            ),
            connected_envelope(
                1,
                proof("", "boot", "incarnation"),
                proof("", "boot", "incarnation"),
            ),
            connected_envelope(
                1,
                proof("session", "boot", "incarnation"),
                proof("other", "boot", "incarnation"),
            ),
            ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: Some(1),
                proof: proof("session", "boot", "incarnation"),
                message: ServerMessage::HostShuttingDown,
            },
        ];

        for (index, mut response) in cases.into_iter().enumerate() {
            if index == 0 {
                response.version = PROTOCOL_VERSION + 1;
            }
            let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
            let server = thread::spawn(move || {
                let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
                write_frame(&mut server_stream, &response).unwrap();
            });
            let error = ControlClient::from_stream(client_stream).err().unwrap();
            assert!(matches!(
                (index, error),
                (0, ControlError::UnsupportedVersion { .. })
                    | (1, ControlError::IncompleteProof)
                    | (2, ControlError::ProofMismatch)
                    | (3, ControlError::UnexpectedMessage { .. })
            ));
            server.join().unwrap();
        }
    }

    #[test]
    fn handshake_rejects_missing_and_incorrect_request_ids() {
        for actual in [None, Some(0), Some(2)] {
            let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
            let server = thread::spawn(move || {
                let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
                let peer_proof = proof("session", "boot", "incarnation");
                let mut response = connected_envelope(1, peer_proof.clone(), peer_proof);
                response.request_id = actual;
                write_frame(&mut server_stream, &response).unwrap();
            });
            assert!(matches!(
                ControlClient::from_stream(client_stream),
                Err(ControlError::RequestIdMismatch { expected: 1, actual: received })
                    if received == actual
            ));
            server.join().unwrap();
        }
    }

    #[test]
    fn handshake_rejects_each_incomplete_body_proof_field() {
        for incomplete in [
            proof("", "boot", "incarnation"),
            proof("session", "", "incarnation"),
            proof("session", "boot", ""),
        ] {
            let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
            let server = thread::spawn(move || {
                let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
                write_frame(
                    &mut server_stream,
                    &connected_envelope(1, proof("session", "boot", "incarnation"), incomplete),
                )
                .unwrap();
            });
            assert!(matches!(
                ControlClient::from_stream(client_stream),
                Err(ControlError::IncompleteProof)
            ));
            server.join().unwrap();
        }
    }

    #[test]
    fn handshake_preserves_remote_and_unexpected_response_errors() {
        for remote_error in [false, true] {
            let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
            let server = thread::spawn(move || {
                let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
                let peer_proof = proof("session", "boot", "incarnation");
                let mut response = connected_envelope(1, peer_proof.clone(), peer_proof);
                response.message = if remote_error {
                    ServerMessage::Error(ProtocolError::new(
                        ProtocolErrorCode::InvalidRequest,
                        "refused",
                        true,
                    ))
                } else {
                    ServerMessage::Response {
                        response: ServerResponse::Accepted,
                    }
                };
                write_frame(&mut server_stream, &response).unwrap();
            });
            let error = ControlClient::from_stream(client_stream).unwrap_err();
            if remote_error {
                assert!(matches!(
                    error,
                    ControlError::Remote {
                        code: ProtocolErrorCode::InvalidRequest,
                        ref message,
                        retryable: true,
                    } if message == "refused"
                ));
            } else {
                assert!(matches!(
                    error,
                    ControlError::UnexpectedMessage {
                        expected: "the connect response",
                        actual: "response",
                    }
                ));
            }
            server.join().unwrap();
        }
    }

    #[test]
    fn handshake_reports_uncorrelated_capacity_only_when_requested() {
        for (policy, version, complete, code) in [
            (
                HandshakePolicy::ReportCapacity,
                PROTOCOL_VERSION,
                true,
                ProtocolErrorCode::QueueFull,
            ),
            (
                HandshakePolicy::Correlated(PROTOCOL_VERSION),
                PROTOCOL_VERSION,
                true,
                ProtocolErrorCode::QueueFull,
            ),
            (
                HandshakePolicy::ReportCapacity,
                PROTOCOL_VERSION + 1,
                true,
                ProtocolErrorCode::QueueFull,
            ),
            (
                HandshakePolicy::ReportCapacity,
                PROTOCOL_VERSION,
                false,
                ProtocolErrorCode::QueueFull,
            ),
            (
                HandshakePolicy::ReportCapacity,
                PROTOCOL_VERSION,
                true,
                ProtocolErrorCode::InvalidRequest,
            ),
        ] {
            let (client, mut daemon) = UnixStream::pair().unwrap();
            let server = thread::spawn(move || {
                let _: ClientEnvelope = read_frame(&mut daemon).unwrap().unwrap();
                write_frame(
                    &mut daemon,
                    &ServerEnvelope {
                        version,
                        request_id: None,
                        proof: proof(if complete { "session" } else { "" }, "boot", "incarnation"),
                        message: ServerMessage::Error(ProtocolError::new(code, "refused", false)),
                    },
                )
                .unwrap();
            });
            let deadline = Instant::now() + Duration::from_secs(5);
            let error = ControlClient::from_stream_at(
                client,
                deadline,
                deadline,
                policy,
                None::<fn() -> Instant>,
            )
            .unwrap_err();
            match (policy, version, complete, code) {
                (
                    HandshakePolicy::ReportCapacity,
                    PROTOCOL_VERSION,
                    true,
                    ProtocolErrorCode::QueueFull,
                ) => {
                    assert!(
                        matches!(error, ControlError::ConnectionRejected { code: ProtocolErrorCode::QueueFull, retryable: false, ref message } if message == "refused")
                    );
                }
                (_, PROTOCOL_VERSION, _, _) => {
                    assert!(matches!(
                        error,
                        ControlError::RequestIdMismatch {
                            expected: 1,
                            actual: None
                        }
                    ));
                }
                _ => assert!(
                    matches!(error, ControlError::UnsupportedVersion { actual } if actual == version)
                ),
            }
            server.join().unwrap();
        }
    }

    #[test]
    fn pre_image_reference_daemon_revision_is_rejected_before_snapshot_or_prompt() {
        const {
            assert!(
                PROTOCOL_VERSION > 104,
                "image reference fields require matched positional peers"
            )
        };
        let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
        let server = thread::spawn(move || {
            let hello: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            assert!(matches!(hello.request, ClientRequest::Connect { .. }));
            let mut response = connected_envelope(
                1,
                proof("session", "boot", "incarnation"),
                proof("session", "boot", "incarnation"),
            );
            response.version = 104;
            write_frame(&mut server_stream, &response).unwrap();
        });
        assert!(matches!(
            ControlClient::from_stream(client_stream),
            Err(ControlError::UnsupportedVersion { actual: 104 })
        ));
        server.join().unwrap();
    }

    #[test]
    fn request_ids_and_remote_errors_fail_closed() {
        for remote_error in [false, true] {
            let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
            let server_proof = proof("session", "boot", "incarnation");
            let peer_proof = server_proof.clone();
            let server = thread::spawn(move || {
                let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
                write_frame(
                    &mut server_stream,
                    &connected_envelope(1, peer_proof.clone(), peer_proof.clone()),
                )
                .unwrap();
                let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
                let message = if remote_error {
                    ServerMessage::Error(ProtocolError::new(
                        ProtocolErrorCode::InvalidRequest,
                        "no",
                        false,
                    ))
                } else {
                    ServerMessage::Response {
                        response: ServerResponse::ListedPage {
                            terminals: Vec::new(),
                            complete: true,
                        },
                    }
                };
                write_frame(
                    &mut server_stream,
                    &ServerEnvelope {
                        version: PROTOCOL_VERSION,
                        request_id: Some(if remote_error { 2 } else { 99 }),
                        proof: peer_proof,
                        message,
                    },
                )
                .unwrap();
            });
            let mut client = ControlClient::from_stream(client_stream).unwrap();
            let error = client.list().unwrap_err();
            assert!(matches!(
                (remote_error, error),
                (false, ControlError::RequestIdMismatch { .. })
                    | (true, ControlError::Remote { .. })
            ));
            server.join().unwrap();
        }
    }

    #[test]
    fn post_handshake_proof_changes_and_unsolicited_streams_fail_closed() {
        for malformed in 0..2 {
            let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
            let pinned = proof("session", "boot", "incarnation");
            let peer_proof = pinned.clone();
            let server = thread::spawn(move || {
                let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
                write_frame(
                    &mut server_stream,
                    &connected_envelope(1, peer_proof.clone(), peer_proof.clone()),
                )
                .unwrap();
                let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
                let response = if malformed == 0 {
                    ServerEnvelope {
                        version: PROTOCOL_VERSION,
                        request_id: Some(2),
                        proof: proof("different", "boot", "incarnation"),
                        message: ServerMessage::Response {
                            response: ServerResponse::ListedPage {
                                terminals: Vec::new(),
                                complete: true,
                            },
                        },
                    }
                } else {
                    ServerEnvelope {
                        version: PROTOCOL_VERSION,
                        request_id: None,
                        proof: peer_proof,
                        message: ServerMessage::Redraw {
                            terminal_id: TerminalId::new(),
                            generation: 1,
                        },
                    }
                };
                write_frame(&mut server_stream, &response).unwrap();
            });
            let mut client = ControlClient::from_stream(client_stream).unwrap();
            let error = client.list().unwrap_err();
            assert!(matches!(
                (malformed, error),
                (0, ControlError::ProofMismatch)
                    | (
                        1,
                        ControlError::UnexpectedMessage {
                            actual: "redraw",
                            ..
                        }
                    )
            ));
            server.join().unwrap();
        }
    }

    #[test]
    fn a_slow_spawn_returns_its_original_descriptor_and_keeps_inventory_edges() {
        check_spawn_replies(false);
    }

    #[test]
    fn a_spawn_reads_queued_acknowledgement_and_replay_after_peer_shutdown() {
        check_spawn_replies(true);
    }

    fn check_spawn_replies(close_after_reply: bool) {
        let _budget = ordinary_budget::quick();
        let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
        let pinned = proof("session", "boot", "incarnation");
        let recipe = LaunchRecipe {
            unset_environment: Default::default(),
            program: "/bin/sh".into(),
            arguments: Vec::new(),
            working_directory: PathBuf::from("/tmp"),
            environment: BTreeMap::new(),
        };
        let session = TerminalSession {
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            id: TerminalId::new(),
            launch: recipe.clone(),
            transcript_path: None,
            resume_hint: None,
            continuity: TerminalContinuity::RelaunchAvailable {
                recipe: recipe.clone(),
                last_exit: None,
            },
        };
        let spawned = session.id;
        let elsewhere = TerminalId::new();
        let peer_proof = pinned.clone();
        let peer_recipe = recipe.clone();
        let peer_session = session.clone();
        let server = thread::spawn(move || {
            let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            write_frame(
                &mut server_stream,
                &connected_envelope(1, peer_proof.clone(), peer_proof.clone()),
            )
            .unwrap();
            let watch: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            assert!(matches!(watch.request, ClientRequest::WatchTerminals));
            write_frame(
                &mut server_stream,
                &ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: Some(watch.request_id),
                    proof: peer_proof.clone(),
                    message: ServerMessage::Response {
                        response: ServerResponse::Accepted,
                    },
                },
            )
            .unwrap();
            let spawn: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            assert_eq!(
                spawn.request,
                ClientRequest::Spawn {
                    session: peer_session,
                    options: TerminalSpawnOptions::default(),
                }
            );
            assert_eq!(spawn.proof, Some(peer_proof.clone()));
            if !close_after_reply {
                // The holder can take longer than the ordinary RPC budget.
                thread::sleep(ordinary_budget::QUICK + Duration::from_millis(100));
            }
            let mut replies = Vec::new();
            for message in [
                ServerMessage::TerminalCreated {
                    terminal: TerminalDescriptor::relaunchable(
                        elsewhere,
                        peer_recipe.clone(),
                        None,
                    ),
                },
                ServerMessage::Response {
                    response: ServerResponse::Spawned {
                        terminal: TerminalDescriptor::relaunchable(spawned, peer_recipe, None),
                    },
                },
                ServerMessage::Synchronized {
                    terminal_id: spawned,
                    generation: 0,
                    event_sequence: 0,
                },
            ] {
                let request_id =
                    matches!(message, ServerMessage::Response { .. }).then_some(spawn.request_id);
                write_frame(
                    &mut replies,
                    &ServerEnvelope {
                        version: PROTOCOL_VERSION,
                        request_id,
                        proof: peer_proof.clone(),
                        message,
                    },
                )
                .unwrap();
            }
            // Queue the acknowledgement and replay in the same write before
            // closing, as a daemon can do at the end of an exchange.
            server_stream.write_all(&replies).unwrap();
            if close_after_reply {
                server_stream.shutdown(std::net::Shutdown::Both).unwrap();
                drop(server_stream);
            } else {
                assert!(
                    read_frame::<ClientEnvelope>(&mut server_stream)
                        .unwrap()
                        .is_none()
                );
            }
        });

        let mut client = ControlClient::from_stream(client_stream).unwrap();
        client.watch_terminals().unwrap();
        let descriptor = client
            .spawn(session, TerminalSpawnOptions::default())
            .unwrap();
        assert_eq!(descriptor.session.id, spawned);
        assert_eq!(descriptor.session.launch, recipe);
        assert_eq!(
            client.next_created_terminal().unwrap().session.id,
            elsewhere
        );
        if close_after_reply {
            assert!(matches!(
                client.read_envelope(),
                Err(ControlError::ConnectionClosed)
            ));
        } else {
            assert_eq!(
                client.stream.read_timeout().unwrap(),
                Some(ordinary_budget::QUICK)
            );
            assert_eq!(
                client.stream.write_timeout().unwrap(),
                Some(ordinary_budget::QUICK)
            );
        }
        drop(client);
        server.join().unwrap();
    }
    #[test]
    fn pending_save_failure_keeps_its_stream_legal_during_recovery_reads() {
        for foreign in [false, true] {
            let (stream, mut peer) = UnixStream::pair().unwrap();
            let pinned = proof("pending-save-stream", "boot", "incarnation");
            let terminal = TerminalId::new();
            let server = thread::spawn(move || {
                let connect: ClientEnvelope = read_frame(&mut peer).unwrap().unwrap();
                write_frame(
                    &mut peer,
                    &connected_envelope(connect.request_id, pinned.clone(), pinned.clone()),
                )
                .unwrap();
                let complete: ClientEnvelope = read_frame(&mut peer).unwrap().unwrap();
                assert!(
                    matches!(complete.request, ClientRequest::CompletePendingTerminal { terminal_id, .. } if terminal_id == terminal)
                );
                write_frame(
                    &mut peer,
                    &ServerEnvelope {
                        version: PROTOCOL_VERSION,
                        request_id: Some(complete.request_id),
                        proof: pinned.clone(),
                        message: ServerMessage::Error(ProtocolError::new(
                            ProtocolErrorCode::Internal,
                            "fixture refused completion save",
                            false,
                        )),
                    },
                )
                .unwrap();
                let list: ClientEnvelope = read_frame(&mut peer).unwrap().unwrap();
                assert!(matches!(
                    list.request,
                    ClientRequest::ListPage { after: None }
                ));
                // Publication succeeded before persistence failed. Its output
                // still arrives during the fallback's view/inventory reads.
                write_frame(
                    &mut peer,
                    &ServerEnvelope {
                        version: PROTOCOL_VERSION,
                        request_id: None,
                        proof: pinned.clone(),
                        message: ServerMessage::Redraw {
                            terminal_id: if foreign { TerminalId::new() } else { terminal },
                            generation: 1,
                        },
                    },
                )
                .unwrap();
                write_frame(
                    &mut peer,
                    &ServerEnvelope {
                        version: PROTOCOL_VERSION,
                        request_id: Some(list.request_id),
                        proof: pinned,
                        message: ServerMessage::Response {
                            response: ServerResponse::ListedPage {
                                terminals: vec![],
                                complete: true,
                            },
                        },
                    },
                )
                .unwrap();
            });
            let mut client = ControlClient::from_stream(stream).unwrap();
            assert!(matches!(
                client.complete_pending_terminal(
                    crate::model::CardId::new(),
                    terminal,
                    TerminalSpawnOptions::default()
                ),
                Err(ControlError::Remote {
                    code: ProtocolErrorCode::Internal,
                    ..
                })
            ));
            let result = client.list();
            if foreign {
                assert!(matches!(
                    result,
                    Err(ControlError::UnexpectedMessage { .. })
                ));
            } else {
                assert!(
                    result.is_ok(),
                    "published worker output interrupted its recovery read: {result:?}"
                );
            }
            server.join().unwrap();
        }
    }

    #[test]
    fn requested_terminal_streams_do_not_break_later_rpc_or_accept_foreign_frames() {
        for invalid in ["unknown", "proof", "request-id"] {
            let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
            server_stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            server_stream
                .set_write_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let pinned = proof("terminal-stream", "boot", "incarnation");
            let recipe = LaunchRecipe {
                program: "/bin/sh".into(),
                arguments: Vec::new(),
                working_directory: "/".into(),
                environment: BTreeMap::new(),
                unset_environment: Default::default(),
            };
            let terminal = TerminalDescriptor::relaunchable(TerminalId::new(), recipe, None);
            let session = terminal.session.clone();
            let expected = session.id;
            let server = thread::spawn(move || {
                let connect: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
                write_frame(
                    &mut server_stream,
                    &connected_envelope(connect.request_id, pinned.clone(), pinned.clone()),
                )
                .unwrap();
                let spawn: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
                assert!(
                    matches!(spawn.request, ClientRequest::Spawn { session, .. } if session.id == expected)
                );
                for (request_id, message) in [
                    (
                        Some(spawn.request_id),
                        ServerMessage::Response {
                            response: ServerResponse::Spawned {
                                terminal: terminal.clone(),
                            },
                        },
                    ),
                    (
                        None,
                        ServerMessage::Synchronized {
                            terminal_id: expected,
                            generation: 0,
                            event_sequence: 0,
                        },
                    ),
                ] {
                    write_frame(
                        &mut server_stream,
                        &ServerEnvelope {
                            version: PROTOCOL_VERSION,
                            request_id,
                            proof: pinned.clone(),
                            message,
                        },
                    )
                    .unwrap();
                }
                let list: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
                assert!(matches!(
                    list.request,
                    ClientRequest::ListPage { after: None }
                ));
                // These genuine terminal-stream message kinds remain legal
                // after the first attachment replay and during a later RPC.
                for message in [
                    ServerMessage::Redraw {
                        terminal_id: expected,
                        generation: 1,
                    },
                    ServerMessage::Snapshot {
                        terminal_id: expected,
                        snapshot: TerminalSnapshot::full(&crate::terminal::RenderSnapshot::empty()),
                    },
                    ServerMessage::TerminalObserved {
                        terminal_id: expected,
                        epoch: 1,
                    },
                    ServerMessage::Event {
                        terminal_id: expected,
                        sequence: 1,
                        event: crate::terminal::ipc::WireTerminalEvent::Bell,
                    },
                    ServerMessage::Synchronized {
                        terminal_id: expected,
                        generation: 1,
                        event_sequence: 1,
                    },
                    ServerMessage::Response {
                        response: ServerResponse::ListedPage {
                            terminals: vec![terminal],
                            complete: true,
                        },
                    },
                ] {
                    let request_id = matches!(message, ServerMessage::Response { .. })
                        .then_some(list.request_id);
                    write_frame(
                        &mut server_stream,
                        &ServerEnvelope {
                            version: PROTOCOL_VERSION,
                            request_id,
                            proof: pinned.clone(),
                            message,
                        },
                    )
                    .unwrap();
                }
                let list: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
                assert!(matches!(
                    list.request,
                    ClientRequest::ListPage { after: None }
                ));
                let mut envelope = ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: None,
                    proof: pinned,
                    message: ServerMessage::Snapshot {
                        terminal_id: if invalid == "unknown" {
                            TerminalId::new()
                        } else {
                            expected
                        },
                        snapshot: TerminalSnapshot::full(&crate::terminal::RenderSnapshot::empty()),
                    },
                };
                if invalid == "proof" {
                    envelope.proof = proof("different", "boot", "incarnation");
                }
                if invalid == "request-id" {
                    envelope.request_id = Some(list.request_id + 1);
                }
                write_frame(&mut server_stream, &envelope).unwrap();
            });
            let mut client = ControlClient::from_stream(client_stream).unwrap();
            assert_eq!(
                client
                    .spawn(session, Default::default())
                    .unwrap()
                    .session
                    .id,
                expected
            );
            assert_eq!(client.list().unwrap()[0].session.id, expected);
            let result = client.list();
            assert!(match invalid {
                "unknown" => matches!(
                    result,
                    Err(ControlError::UnexpectedMessage {
                        actual: "snapshot",
                        ..
                    })
                ),
                "proof" => matches!(result, Err(ControlError::ProofMismatch)),
                "request-id" => matches!(result, Err(ControlError::RequestIdMismatch { .. })),
                _ => unreachable!(),
            });
            drop(client);
            server.join().unwrap();
        }
    }

    #[test]
    fn update_captures_chat_history_once_and_detaches_before_the_stop() {
        let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
        let pinned = proof("session", "boot", "incarnation");
        let session = crate::chat::Session {
            id: TerminalId::new(),
            launch: crate::chat::Launch {
                provider: crate::agent::Provider::Codex,
                recipe: LaunchRecipe {
                    program: "codex".into(),
                    arguments: vec![],
                    working_directory: "/work".into(),
                    environment: Default::default(),
                    unset_environment: Default::default(),
                },
                session_id: Some("recorded".into()),
                draft_model: None,
            },
            proof: Some(pinned.clone()),
            terminal: None,
            owned_codex_listener: None,
            native_continuity: Default::default(),
        };
        let peer_session = session.clone();
        let server = thread::spawn(move || {
            let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            write_frame(
                &mut server_stream,
                &connected_envelope(1, pinned.clone(), pinned.clone()),
            )
            .unwrap();
            let respond = |stream: &mut UnixStream, request_id, response| {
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
            {
                let attach: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
                assert_eq!(
                    attach.request,
                    ClientRequest::ChatAttach {
                        session: peer_session.clone()
                    }
                );
                respond(
                    &mut server_stream,
                    attach.request_id,
                    ServerResponse::ChatAttached {
                        session: peer_session.clone(),
                        snapshot: crate::chat::Snapshot {
                            ready: true,
                            busy: true,
                            ..Default::default()
                        },
                    },
                );
                let detach: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
                assert_eq!(
                    detach.request,
                    ClientRequest::ChatDetach {
                        chat_id: peer_session.id
                    }
                );
                respond(
                    &mut server_stream,
                    detach.request_id,
                    ServerResponse::Detached,
                );
            }
        });
        let mut client = ControlClient::from_stream(client_stream).unwrap();
        let snapshot = client.capture_chat_snapshot(session.clone()).unwrap();
        assert!(snapshot.ready);
        assert!(snapshot.busy);
        assert!(!client.attached_chats.contains(&session.id));
        server.join().unwrap();
    }

    #[test]
    fn reviewed_chat_close_distinguishes_attachment_changes_from_lost_replies() {
        for (exact_review, lose_reply) in [(false, false), (true, false), (true, true)] {
            let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
            let pinned = proof("session", "boot", "incarnation");
            let source = crate::chat::Session {
                id: TerminalId::new(),
                launch: crate::chat::Launch {
                    provider: crate::agent::Provider::Claude,
                    recipe: LaunchRecipe {
                        program: "fake-claude".into(),
                        arguments: vec![],
                        working_directory: "/work".into(),
                        environment: Default::default(),
                        unset_environment: Default::default(),
                    },
                    session_id: Some("reviewed".into()),
                    draft_model: None,
                },
                proof: Some(pinned.clone()),
                terminal: None,
                owned_codex_listener: None,
                native_continuity: Default::default(),
            };
            let mut replaced = source.clone();
            if !lose_reply {
                replaced.launch.session_id = Some("replacement".into());
            }
            let chat_id = source.id;
            let server = thread::spawn(move || {
                let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
                write_frame(
                    &mut server_stream,
                    &connected_envelope(1, pinned.clone(), pinned.clone()),
                )
                .unwrap();
                let attach: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
                assert!(matches!(attach.request, ClientRequest::ChatAttach { .. }));
                write_frame(
                    &mut server_stream,
                    &ServerEnvelope {
                        version: PROTOCOL_VERSION,
                        request_id: Some(attach.request_id),
                        proof: pinned.clone(),
                        message: ServerMessage::Response {
                            response: ServerResponse::ChatAttached {
                                session: replaced,
                                snapshot: Default::default(),
                            },
                        },
                    },
                )
                .unwrap();
                let detach: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
                assert_eq!(
                    detach.request,
                    if exact_review && !lose_reply {
                        ClientRequest::ChatDetach { chat_id }
                    } else {
                        ClientRequest::ChatClose { chat_id }
                    }
                );
                if lose_reply {
                    return;
                }
                write_frame(
                    &mut server_stream,
                    &ServerEnvelope {
                        version: PROTOCOL_VERSION,
                        request_id: Some(detach.request_id),
                        proof: pinned,
                        message: ServerMessage::Response {
                            response: if exact_review {
                                ServerResponse::Detached
                            } else {
                                ServerResponse::ChatClosed {
                                    chat_id,
                                    snapshot: Default::default(),
                                }
                            },
                        },
                    },
                )
                .unwrap();
                assert!(
                    read_frame::<ClientEnvelope>(&mut server_stream)
                        .unwrap()
                        .is_none()
                );
            });
            let mut client = ControlClient::from_stream(client_stream).unwrap();
            if lose_reply {
                assert!(matches!(
                    client.close_chat_with_snapshot_tracked(source),
                    Err(ChatCloseError {
                        error: ControlError::ConnectionClosed,
                        sent: true,
                    })
                ));
            } else if exact_review {
                assert!(matches!(
                    client.close_chat_with_snapshot_tracked(source),
                    Err(ChatCloseError {
                        error: ControlError::UnexpectedResponse { .. },
                        sent: false,
                    })
                ));
            } else {
                client
                    .close_chat(source)
                    .expect("ordinary pane close accepts an authenticated resolved alias");
            }
            if !lose_reply {
                assert!(client.attached_chats.is_empty());
            }
            drop(client);
            server.join().unwrap();
        }
    }

    /// Closing a chat attaches this connection to it, and the interrupt the
    /// close delivers is reported to every attached client before the answer.
    /// Neither the close nor the requests after it may mistake that report for
    /// a stray response; a chat this connection never attached still may not
    /// interleave.
    #[test]
    fn closing_a_chat_survives_its_own_notifications_but_no_one_elses() {
        use crate::agent::ActivityState;

        let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
        let pinned = proof("session", "boot", "incarnation");
        let recipe = LaunchRecipe {
            unset_environment: Default::default(),
            program: "/bin/sh".into(),
            arguments: Vec::new(),
            working_directory: PathBuf::from("/tmp"),
            environment: BTreeMap::new(),
        };
        let session = |id| crate::chat::Session {
            native_continuity: Default::default(),
            owned_codex_listener: None,
            id,
            launch: crate::chat::Launch {
                provider: crate::agent::Provider::Codex,
                recipe: recipe.clone(),
                session_id: None,
                draft_model: None,
            },
            proof: Some(pinned.clone()),
            terminal: None,
        };
        let [closed, refused, elsewhere] =
            [TerminalId::new(), TerminalId::new(), TerminalId::new()];
        let peer_proof = pinned.clone();
        let server = thread::spawn(move || {
            let send = |stream: &mut UnixStream, request_id, message| {
                write_frame(
                    stream,
                    &ServerEnvelope {
                        version: PROTOCOL_VERSION,
                        request_id,
                        proof: peer_proof.clone(),
                        message,
                    },
                )
                .unwrap();
            };
            let respond = |stream: &mut UnixStream, request_id, response| {
                send(
                    stream,
                    Some(request_id),
                    ServerMessage::Response { response },
                );
            };
            let activity = |chat_id, state: ActivityState| ServerMessage::ChatActivity {
                chat_id,
                state,
                generation: 1,
            };
            let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            write_frame(
                &mut server_stream,
                &connected_envelope(1, peer_proof.clone(), peer_proof.clone()),
            )
            .unwrap();

            // A close the daemon carries out.
            let attach: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            let ClientRequest::ChatAttach { session } = attach.request else {
                panic!("expected an attachment, got {:?}", attach.request);
            };
            assert_eq!(session.id, closed);
            // Subscribed before the answer is queued, a working chat can
            // report ahead of it.
            send(
                &mut server_stream,
                None,
                activity(closed, ActivityState::Working),
            );
            send(
                &mut server_stream,
                None,
                ServerMessage::ChatQueueEnded {
                    source: session.clone(),
                    execution: uuid::Uuid::new_v4(),
                    current: true,
                },
            );
            respond(
                &mut server_stream,
                attach.request_id,
                ServerResponse::ChatAttached {
                    session,
                    snapshot: crate::chat::Snapshot::default(),
                },
            );
            send(
                &mut server_stream,
                None,
                ServerMessage::ChatObserved {
                    chat_id: closed,
                    epoch: 1,
                },
            );
            let close: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            assert_eq!(close.request, ClientRequest::ChatClose { chat_id: closed });
            send(
                &mut server_stream,
                None,
                activity(closed, ActivityState::Idle),
            );
            send(
                &mut server_stream,
                None,
                ServerMessage::ChatChanged { chat_id: closed },
            );
            respond(
                &mut server_stream,
                close.request_id,
                ServerResponse::ChatClosed {
                    chat_id: closed,
                    snapshot: crate::chat::Snapshot::default(),
                },
            );

            // A close the daemon refuses: the connection detaches instead.
            let attach: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            let ClientRequest::ChatAttach { session } = attach.request else {
                panic!("expected an attachment, got {:?}", attach.request);
            };
            respond(
                &mut server_stream,
                attach.request_id,
                ServerResponse::ChatAttached {
                    session,
                    snapshot: crate::chat::Snapshot::default(),
                },
            );
            let close: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            send(
                &mut server_stream,
                None,
                activity(refused, ActivityState::Working),
            );
            send(
                &mut server_stream,
                Some(close.request_id),
                ServerMessage::Error(ProtocolError::new(
                    ProtocolErrorCode::TerminalUnavailable,
                    "The thread changed while its previous actor was closing.",
                    false,
                )),
            );
            let detach: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            assert_eq!(
                detach.request,
                ClientRequest::ChatDetach { chat_id: refused }
            );
            send(
                &mut server_stream,
                None,
                activity(refused, ActivityState::Idle),
            );
            respond(
                &mut server_stream,
                detach.request_id,
                ServerResponse::Detached,
            );

            // A refused attachment subscribes nothing, so nothing is detached.
            let attach: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            send(
                &mut server_stream,
                Some(attach.request_id),
                ServerMessage::Error(ProtocolError::new(
                    ProtocolErrorCode::TerminalUnavailable,
                    "Exact native chat not found; no replacement process was spawned",
                    false,
                )),
            );

            // The connection stays in step for the next request, and a chat it
            // never attached cannot answer for it.
            let list: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            assert_eq!(list.request, ClientRequest::ChatList);
            respond(
                &mut server_stream,
                list.request_id,
                ServerResponse::ChatListed {
                    sessions: Vec::new(),
                },
            );
            let list: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            send(
                &mut server_stream,
                None,
                activity(elsewhere, ActivityState::Idle),
            );
            respond(
                &mut server_stream,
                list.request_id,
                ServerResponse::ChatListed {
                    sessions: Vec::new(),
                },
            );
        });

        let mut client = ControlClient::from_stream(client_stream).unwrap();
        client.close_chat(session(closed)).unwrap();
        assert_eq!(client.stream.read_timeout().unwrap(), Some(IO_TIMEOUT));
        assert!(matches!(
            client.close_chat(session(refused)),
            Err(ControlError::Remote {
                code: ProtocolErrorCode::TerminalUnavailable,
                ..
            })
        ));
        assert_eq!(client.stream.read_timeout().unwrap(), Some(IO_TIMEOUT));
        assert!(matches!(
            client.close_chat(session(elsewhere)),
            Err(ControlError::Remote {
                code: ProtocolErrorCode::TerminalUnavailable,
                ..
            })
        ));
        assert!(client.attached_chats.is_empty());
        let foreign_queue = ServerMessage::ChatQueueEnded {
            source: session(elsewhere),
            execution: uuid::Uuid::new_v4(),
            current: true,
        };
        assert_eq!(client.absorb(foreign_queue.clone()), Some(foreign_queue));
        assert!(client.list_chats().unwrap().is_empty());
        assert!(matches!(
            client.list_chats(),
            Err(ControlError::UnexpectedMessage {
                actual: "chat_activity",
                ..
            })
        ));
        server.join().unwrap();
    }

    // Exercise the actual public client over framed sockets. A following List
    // proves whether retirement incorrectly sent another Detach, without a
    // timeout-based negative or accepting TerminalNotFound as success.
    fn public_terminal_close_exchange(
        checked: bool,
        case: &str,
    ) -> Result<terminal::ipc::TerminalCloseResult, ControlError> {
        public_terminal_close_exchange_source(checked, case, false)
    }

    fn public_terminal_close_exchange_source(
        checked: bool,
        case: &str,
        source_checked: bool,
    ) -> Result<terminal::ipc::TerminalCloseResult, ControlError> {
        use terminal::ipc::TerminalCloseResult;
        // "late-closed" answers after the ordinary budget; keep that one short.
        let _budget = (case == "late-closed").then(ordinary_budget::quick);
        fn reply(
            stream: &mut UnixStream,
            pinned: &HostSessionProof,
            request_id: Option<u64>,
            message: ServerMessage,
        ) {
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
        }
        fn request(
            stream: &mut UnixStream,
            pinned: &HostSessionProof,
            expected_id: u64,
        ) -> ClientRequest {
            let envelope: ClientEnvelope = read_frame(stream).unwrap().unwrap();
            assert_eq!(envelope.version, PROTOCOL_VERSION);
            assert_eq!(envelope.request_id, expected_id);
            assert_eq!(envelope.proof.as_ref(), Some(pinned));
            envelope.request
        }
        let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
        server_stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        server_stream
            .set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let pinned = proof("close-owner", "boot", "incarnation");
        let terminal = TerminalDescriptor::relaunchable(
            TerminalId::new(),
            LaunchRecipe {
                program: "/bin/sh".into(),
                arguments: Vec::new(),
                working_directory: "/fixture".into(),
                environment: Default::default(),
                unset_environment: Default::default(),
            },
            None,
        );
        let id = terminal.session.id;
        let source = terminal.session.clone();
        let basis = crate::workspace_model::views::TerminalRemovalBasis::Worker {
            owner: pinned.clone(),
            instance: uuid::Uuid::new_v4(),
        };
        let peer_source = source.clone();
        let peer_basis = basis.clone();
        let case = case.to_owned();
        let peer_case = case.clone();
        let server = thread::spawn(move || {
            let connect: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            assert!(matches!(connect.request, ClientRequest::Connect { .. }));
            assert_eq!(connect.request_id, 1);
            assert_eq!(connect.proof, None);
            write_frame(
                &mut server_stream,
                &connected_envelope(1, pinned.clone(), pinned.clone()),
            )
            .unwrap();
            assert!(matches!(
                request(&mut server_stream, &pinned, 2),
                ClientRequest::Attach {
                    terminal_id,
                    after_generation: 0,
                    after_event_sequence: 0,
                } if terminal_id == id
            ));
            if peer_case == "attach-missing" {
                reply(
                    &mut server_stream,
                    &pinned,
                    Some(2),
                    ServerMessage::Error(ProtocolError::new(
                        ProtocolErrorCode::TerminalNotFound,
                        "fixture terminal disappeared before Attach",
                        false,
                    )),
                );
                assert_eq!(
                    request(&mut server_stream, &pinned, 3),
                    ClientRequest::ListPage { after: None }
                );
                reply(
                    &mut server_stream,
                    &pinned,
                    Some(3),
                    ServerMessage::Response {
                        response: ServerResponse::ListedPage {
                            terminals: vec![],
                            complete: true,
                        },
                    },
                );
                return;
            }
            reply(
                &mut server_stream,
                &pinned,
                Some(2),
                ServerMessage::Response {
                    response: ServerResponse::Attached { terminal },
                },
            );
            reply(
                &mut server_stream,
                &pinned,
                None,
                ServerMessage::Synchronized {
                    terminal_id: id,
                    generation: 0,
                    event_sequence: 0,
                },
            );
            let close = request(&mut server_stream, &pinned, 3);
            assert_eq!(
                close,
                if source_checked {
                    ClientRequest::CloseTerminalSource {
                        session: peer_source,
                        basis: peer_basis,
                        completed_only: false,
                        allow_active: false,
                        capture: None,
                    }
                } else if checked {
                    ClientRequest::CloseTerminalChecked {
                        terminal_id: id,
                        allow_active: false,
                    }
                } else {
                    ClientRequest::ShutdownTerminal { terminal_id: id }
                }
            );
            if peer_case == "disconnect" {
                return;
            }
            if peer_case == "late-closed" {
                thread::sleep(ordinary_budget::QUICK + Duration::from_millis(500));
            }
            let message = match peer_case.as_str() {
                "remote-error" => ServerMessage::Error(ProtocolError::new(
                    ProtocolErrorCode::TerminalUnavailable,
                    "original cleanup remains unconfirmed",
                    true,
                )),
                _ if checked => ServerMessage::Response {
                    response: ServerResponse::TerminalCloseChecked {
                        terminal_id: if peer_case == "wrong-terminal" {
                            TerminalId::new()
                        } else {
                            id
                        },
                        outcome: match peer_case.as_str() {
                            "active" => TerminalCloseResult::Active,
                            "unknown" => TerminalCloseResult::Unknown("original retained".into()),
                            _ => TerminalCloseResult::Closed,
                        },
                    },
                },
                _ => ServerMessage::Response {
                    response: ServerResponse::Accepted,
                },
            };
            let mut envelope = ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: Some(3),
                proof: pinned.clone(),
                message,
            };
            match peer_case.as_str() {
                "wrong-proof" => envelope.proof = proof("foreign", "boot", "incarnation"),
                "wrong-version" => envelope.version += 1,
                "wrong-request" => envelope.request_id = Some(999),
                _ => {}
            }
            if source_checked {
                reply(
                    &mut server_stream,
                    &pinned,
                    None,
                    ServerMessage::Redraw {
                        terminal_id: id,
                        generation: 1,
                    },
                );
            }
            write_frame(&mut server_stream, &envelope).unwrap();
            let mut next = 4;
            if !matches!(peer_case.as_str(), "closed" | "late-closed") {
                assert_eq!(
                    request(&mut server_stream, &pinned, next),
                    ClientRequest::Detach { terminal_id: id },
                    "nonretired/failed close must still balance its attachment"
                );
                reply(
                    &mut server_stream,
                    &pinned,
                    Some(next),
                    if peer_case == "remote-error" {
                        // This second error must not replace the action error.
                        ServerMessage::Error(ProtocolError::new(
                            ProtocolErrorCode::TerminalNotFound,
                            "detach found no terminal",
                            false,
                        ))
                    } else {
                        ServerMessage::Response {
                            response: ServerResponse::Detached,
                        }
                    },
                );
                next += 1;
            }
            assert_eq!(
                request(&mut server_stream, &pinned, next),
                ClientRequest::ListPage { after: None },
                "confirmed retirement must be followed by List, never Detach"
            );
            reply(
                &mut server_stream,
                &pinned,
                Some(next),
                ServerMessage::Response {
                    response: ServerResponse::ListedPage {
                        terminals: Vec::new(),
                        complete: true,
                    },
                },
            );
        });
        let mut client = ControlClient::from_stream(client_stream).unwrap();
        let result = if source_checked {
            client.close_terminal_source(source, basis, false, false)
        } else if checked {
            client.close_terminal_checked(id, false)
        } else {
            client
                .close_terminal(id)
                .map(|()| TerminalCloseResult::Closed)
        };
        if case != "disconnect" {
            assert!(client.list().unwrap().is_empty());
        }
        server.join().unwrap();
        result
    }

    #[test]
    fn source_checked_terminal_close_accepts_streaming_before_its_reply() {
        for case in ["closed", "active", "unknown", "remote-error"] {
            let result = public_terminal_close_exchange_source(true, case, true);
            assert_eq!(result.is_ok(), case != "remote-error", "{case}: {result:?}");
        }
        assert!(
            matches!(public_terminal_close_exchange_source(true, "attach-missing", true),
            Err(ControlError::Remote { code: ProtocolErrorCode::TerminalCloseSourceAbsent, message, retryable: false })
                if message == crate::terminal_ipc::TERMINAL_CLOSE_SOURCE_ABSENT)
        );
    }

    #[test]
    fn confirmed_public_terminal_closes_do_not_detach_the_retired_id() {
        for checked in [false, true] {
            assert_eq!(
                public_terminal_close_exchange(checked, "closed").unwrap(),
                terminal::ipc::TerminalCloseResult::Closed
            );
        }
    }

    #[test]
    fn terminal_snapshot_shares_one_deadline_from_attachment_through_detach() {
        #[derive(Clone, Copy, Debug)]
        enum Case {
            AttachRemote,
            HoldReplay,
            HoldVisibility,
            HoldCaptureReplay,
            HoldSnapshot,
            HoldAcknowledgement,
            HoldDetach,
            DetachRemote,
            Remote,
            InvalidMessage,
            ReplayBehindSync,
            Complete,
        }

        let _budget = ordinary_budget::quick();
        for case in [
            Case::AttachRemote,
            Case::HoldReplay,
            Case::HoldVisibility,
            Case::HoldCaptureReplay,
            Case::HoldSnapshot,
            Case::HoldAcknowledgement,
            Case::HoldDetach,
            Case::DetachRemote,
            Case::Remote,
            Case::InvalidMessage,
            Case::ReplayBehindSync,
            Case::Complete,
        ] {
            let terminal_id = TerminalId::new();
            let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
            server_stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let server = thread::spawn(move || {
                let pinned = proof("snapshot", "boot", "incarnation");
                let expect = |stream: &mut UnixStream, expected| {
                    let envelope: ClientEnvelope = read_frame(stream).unwrap().unwrap();
                    assert_eq!(envelope.request, expected);
                    envelope.request_id
                };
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
                let reply = |stream: &mut UnixStream, request_id, response| {
                    send(
                        stream,
                        Some(request_id),
                        ServerMessage::Response { response },
                    );
                };
                let expect_disconnect = |stream: &mut UnixStream| {
                    let timeout = if matches!(case, Case::HoldReplay | Case::HoldCaptureReplay) {
                        1600
                    } else {
                        700
                    };
                    stream
                        .set_read_timeout(Some(Duration::from_millis(timeout)))
                        .unwrap();
                    let next = read_frame::<ClientEnvelope>(stream);
                    assert!(matches!(next, Ok(None)), "{case:?}: {next:?}");
                };
                let connect: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
                write_frame(
                    &mut server_stream,
                    &connected_envelope(connect.request_id, pinned.clone(), pinned.clone()),
                )
                .unwrap();
                let attach = expect(
                    &mut server_stream,
                    ClientRequest::Attach {
                        terminal_id,
                        after_generation: SUPPRESS_GRID_REPLAY,
                        after_event_sequence: u64::MAX,
                    },
                );
                if matches!(case, Case::AttachRemote) {
                    send(
                        &mut server_stream,
                        Some(attach),
                        ServerMessage::Error(ProtocolError::new(
                            ProtocolErrorCode::TerminalUnavailable,
                            "could not prepare replay",
                            true,
                        )),
                    );
                    expect_disconnect(&mut server_stream);
                    return;
                }
                let terminal = TerminalDescriptor::relaunchable(
                    terminal_id,
                    LaunchRecipe {
                        program: "/bin/sh".into(),
                        arguments: Vec::new(),
                        working_directory: "/".into(),
                        environment: Default::default(),
                        unset_environment: Default::default(),
                    },
                    None,
                );
                reply(
                    &mut server_stream,
                    attach,
                    ServerResponse::Attached {
                        terminal: terminal.clone(),
                    },
                );
                if matches!(case, Case::HoldReplay) {
                    expect_disconnect(&mut server_stream);
                    return;
                }
                if matches!(case, Case::HoldVisibility) {
                    thread::sleep(Duration::from_millis(750));
                }
                send(
                    &mut server_stream,
                    None,
                    ServerMessage::Synchronized {
                        terminal_id,
                        generation: 0,
                        event_sequence: 0,
                    },
                );
                let visible = expect(
                    &mut server_stream,
                    ClientRequest::SetVisibility {
                        terminal_id,
                        visibility: TerminalVisibility::Visible,
                    },
                );
                if matches!(case, Case::HoldVisibility) {
                    expect_disconnect(&mut server_stream);
                    return;
                }
                reply(&mut server_stream, visible, ServerResponse::Accepted);
                let capture = expect(
                    &mut server_stream,
                    ClientRequest::Attach {
                        terminal_id,
                        after_generation: 0,
                        after_event_sequence: u64::MAX,
                    },
                );
                reply(
                    &mut server_stream,
                    capture,
                    ServerResponse::Attached { terminal },
                );
                if matches!(case, Case::HoldCaptureReplay) {
                    expect_disconnect(&mut server_stream);
                    return;
                }
                if matches!(case, Case::ReplayBehindSync) {
                    let render = crate::terminal::RenderSnapshot {
                        generation: 2,
                        ..crate::terminal::RenderSnapshot::empty()
                    };
                    send(
                        &mut server_stream,
                        None,
                        ServerMessage::Snapshot {
                            terminal_id,
                            snapshot: TerminalSnapshot::full(&render),
                        },
                    );
                }
                send(
                    &mut server_stream,
                    None,
                    ServerMessage::Synchronized {
                        terminal_id,
                        generation: if matches!(case, Case::ReplayBehindSync) {
                            3
                        } else {
                            0
                        },
                        event_sequence: 0,
                    },
                );
                let read_snapshot = |stream: &mut UnixStream| {
                    expect(
                        stream,
                        ClientRequest::Snapshot {
                            terminal_id,
                            after_generation: 0,
                        },
                    )
                };
                let mut snapshot = read_snapshot(&mut server_stream);
                if matches!(case, Case::Remote) {
                    send(
                        &mut server_stream,
                        Some(snapshot),
                        ServerMessage::Error(ProtocolError::new(
                            ProtocolErrorCode::TerminalUnavailable,
                            "could not read terminal snapshot",
                            true,
                        )),
                    );
                    let detach = expect(&mut server_stream, ClientRequest::Detach { terminal_id });
                    reply(&mut server_stream, detach, ServerResponse::Detached);
                    let version = expect(&mut server_stream, ClientRequest::BuildInfo);
                    reply(
                        &mut server_stream,
                        version,
                        ServerResponse::BuildInfo {
                            version: "test".into(),
                        },
                    );
                    return;
                }
                if matches!(case, Case::InvalidMessage) {
                    send(&mut server_stream, None, ServerMessage::HostShuttingDown);
                    expect_disconnect(&mut server_stream);
                    return;
                }
                if matches!(case, Case::Complete) {
                    reply(
                        &mut server_stream,
                        snapshot,
                        ServerResponse::Snapshot {
                            terminal_id,
                            snapshot: None,
                        },
                    );
                    snapshot = read_snapshot(&mut server_stream);
                }
                for sequence in 1..=3 {
                    if matches!(
                        case,
                        Case::HoldSnapshot | Case::HoldAcknowledgement | Case::HoldDetach
                    ) {
                        thread::sleep(Duration::from_millis(250));
                    }
                    send(
                        &mut server_stream,
                        None,
                        ServerMessage::Event {
                            terminal_id,
                            sequence,
                            event: crate::terminal::ipc::WireTerminalEvent::Bell,
                        },
                    );
                }
                if !matches!(case, Case::HoldSnapshot) {
                    let render = crate::terminal::RenderSnapshot {
                        generation: 3,
                        ..crate::terminal::RenderSnapshot::empty()
                    };
                    reply(
                        &mut server_stream,
                        snapshot,
                        ServerResponse::Snapshot {
                            terminal_id,
                            snapshot: Some(TerminalSnapshot::full(&render)),
                        },
                    );
                    let acknowledgement = expect(
                        &mut server_stream,
                        ClientRequest::AcknowledgeRedraw {
                            terminal_id,
                            generation: 3,
                        },
                    );
                    if !matches!(case, Case::HoldAcknowledgement) {
                        reply(
                            &mut server_stream,
                            acknowledgement,
                            ServerResponse::Accepted,
                        );
                        let detach =
                            expect(&mut server_stream, ClientRequest::Detach { terminal_id });
                        if matches!(case, Case::DetachRemote) {
                            send(
                                &mut server_stream,
                                Some(detach),
                                ServerMessage::Error(ProtocolError::new(
                                    ProtocolErrorCode::TerminalNotFound,
                                    "terminal exited",
                                    false,
                                )),
                            );
                        } else if !matches!(case, Case::HoldDetach) {
                            reply(&mut server_stream, detach, ServerResponse::Detached);
                            return;
                        }
                    }
                }
                expect_disconnect(&mut server_stream);
            });
            let mut client = ControlClient::from_stream(client_stream).unwrap();
            let result = client.snapshot(terminal_id);
            if matches!(case, Case::Remote) {
                assert_eq!(client.daemon_version().unwrap(), "test");
            }
            server.join().unwrap();
            match case {
                Case::AttachRemote => assert!(
                    matches!(
                        result,
                        Err(ControlError::Remote { code: ProtocolErrorCode::TerminalUnavailable, ref message, retryable: true })
                            if message == "could not prepare replay"
                    ),
                    "{result:?}"
                ),
                Case::Complete | Case::HoldDetach | Case::DetachRemote | Case::ReplayBehindSync => {
                    let snapshot = result.unwrap();
                    assert_eq!(snapshot.terminal_id, terminal_id);
                    assert_eq!(snapshot.generation, 3);
                    assert_eq!(client.stream.read_timeout().unwrap(), Some(io_timeout()));
                    assert_eq!(client.stream.write_timeout().unwrap(), Some(io_timeout()));
                }
                Case::Remote => assert!(
                    matches!(
                        result,
                        Err(ControlError::Remote { code: ProtocolErrorCode::TerminalUnavailable, ref message, retryable: true })
                            if message == "could not read terminal snapshot"
                    ),
                    "{result:?}"
                ),
                Case::InvalidMessage => assert!(
                    matches!(result, Err(ControlError::UnexpectedMessage { .. })),
                    "{result:?}"
                ),
                Case::HoldReplay
                | Case::HoldVisibility
                | Case::HoldCaptureReplay
                | Case::HoldSnapshot
                | Case::HoldAcknowledgement => {
                    let expected_phase = match case {
                        Case::HoldReplay => "attaching to the terminal",
                        Case::HoldVisibility => "making the terminal visible",
                        Case::HoldCaptureReplay | Case::HoldSnapshot => {
                            "reading the terminal snapshot"
                        }
                        Case::HoldAcknowledgement => "acknowledging the terminal snapshot",
                        _ => unreachable!(),
                    };
                    let error = result.unwrap_err();
                    assert!(
                        matches!(&error, ControlError::SnapshotTimeout { phase, budget }
                        if *phase == expected_phase && *budget == ordinary_budget::QUICK),
                        "{case:?}: {error:?}"
                    );
                    assert_eq!(
                        error.to_string(),
                        format!(
                            "timed out {expected_phase} within the 1 s total budget for a terminal snapshot. Retrying may help."
                        )
                    );
                }
            }
        }
    }

    #[test]
    fn terminal_snapshot_preserves_completed_results_at_the_deadline() {
        let deadline = Instant::now();
        let terminal_id = TerminalId::new();
        let snapshot = RenderedSnapshot::from_snapshot(
            terminal_id,
            TerminalSnapshot::full(&crate::terminal::RenderSnapshot::empty()),
        )
        .unwrap();
        let remote = ControlError::Remote {
            code: ProtocolErrorCode::TerminalUnavailable,
            message: "could not read terminal snapshot".into(),
            retryable: true,
        };
        let finish_poll = |result| {
            let now = std::cell::Cell::new(deadline - Duration::from_nanos(1));
            let mut result = Some(result);
            poll_snapshot_until(
                deadline,
                || now.get(),
                || {
                    now.set(deadline);
                    result.take().expect("no retry at the deadline")
                },
            )
        };

        let (stream, mut peer) = UnixStream::pair().unwrap();
        let pinned = proof("snapshot", "boot", "incarnation");
        write_frame(&mut peer, &connected_envelope(1, pinned.clone(), pinned)).unwrap();
        let mut client = ControlClient::from_stream(stream).unwrap();
        let _: ClientEnvelope = read_frame(&mut peer).unwrap().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        client.terminal_streams.insert(terminal_id);
        let completed = finish_poll(Ok(Some(snapshot))).map(|value| value.unwrap());
        assert_eq!(
            client
                .finish_snapshot(terminal_id, deadline, completed)
                .unwrap()
                .terminal_id,
            terminal_id
        );
        assert!(read_frame::<ClientEnvelope>(&mut peer).unwrap().is_none());
        assert!(matches!(
            finish_poll(Err(remote)),
            Err(ControlError::Remote { .. })
        ));
        assert!(matches!(
            finish_poll(Err(ControlError::ConnectionClosed)),
            Err(ControlError::ConnectionClosed)
        ));
        assert!(matches!(finish_poll(Ok(None)), Ok(None)));
    }

    #[test]
    fn terminal_wait_cancels_unfinished_exchanges_and_preserves_an_observed_match() {
        use std::io::Read as _;

        #[derive(Clone, Copy, Debug)]
        enum Case {
            Attach,
            Replay,
            InvalidReplay,
            Snapshot,
            Acknowledge,
            Detach,
            Complete,
        }

        let _budget = ordinary_budget::quick();
        for case in [
            Case::Attach,
            Case::Replay,
            Case::InvalidReplay,
            Case::Snapshot,
            Case::Acknowledge,
            Case::Detach,
            Case::Complete,
        ] {
            let terminal_id = TerminalId::new();
            let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
            server_stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let pinned = proof("slow-attach", "boot", "incarnation");
            let server = thread::spawn(move || {
                let connect: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
                write_frame(
                    &mut server_stream,
                    &connected_envelope(connect.request_id, pinned.clone(), pinned.clone()),
                )
                .unwrap();
                let reply = |stream: &mut UnixStream, request_id, response| {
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
                let attach: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
                assert!(matches!(
                    attach.request,
                    ClientRequest::Attach { terminal_id: id, .. } if id == terminal_id
                ));
                if !matches!(case, Case::Attach) {
                    let recipe = LaunchRecipe {
                        program: "/bin/sh".into(),
                        arguments: Vec::new(),
                        working_directory: "/".into(),
                        environment: BTreeMap::new(),
                        unset_environment: Default::default(),
                    };
                    let terminal = TerminalDescriptor::relaunchable(terminal_id, recipe, None);
                    reply(
                        &mut server_stream,
                        attach.request_id,
                        ServerResponse::Attached { terminal },
                    );
                }
                if matches!(case, Case::InvalidReplay) {
                    reply(
                        &mut server_stream,
                        attach.request_id,
                        ServerResponse::Accepted,
                    );
                }
                if !matches!(case, Case::Attach | Case::Replay | Case::InvalidReplay) {
                    write_frame(
                        &mut server_stream,
                        &ServerEnvelope {
                            version: PROTOCOL_VERSION,
                            request_id: None,
                            proof: pinned.clone(),
                            message: ServerMessage::Synchronized {
                                terminal_id,
                                generation: 0,
                                event_sequence: 0,
                            },
                        },
                    )
                    .unwrap();
                    let visible: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
                    assert!(matches!(visible.request, ClientRequest::SetVisibility {
                        terminal_id: id, visibility: TerminalVisibility::Visible
                    } if id == terminal_id));
                    reply(
                        &mut server_stream,
                        visible.request_id,
                        ServerResponse::Accepted,
                    );
                    let snapshot: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
                    assert!(matches!(snapshot.request, ClientRequest::Snapshot {
                        terminal_id: id, ..
                    } if id == terminal_id));
                    if matches!(case, Case::Snapshot) {
                        let redraw = ServerEnvelope {
                            version: PROTOCOL_VERSION,
                            request_id: None,
                            proof: pinned.clone(),
                            message: ServerMessage::Redraw {
                                terminal_id,
                                generation: 1,
                            },
                        };
                        // Each frame arrives within a fresh per-read timeout. No
                        // snapshot reply arrives within the overall wait budget.
                        for _ in 0..30 {
                            if let Err(error) = write_frame(&mut server_stream, &redraw) {
                                assert!(matches!(error, FrameError::Io(error)
                                    if matches!(error.kind(), io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset)));
                                break;
                            }
                            thread::sleep(Duration::from_millis(40));
                        }
                    } else {
                        reply(
                            &mut server_stream,
                            snapshot.request_id,
                            ServerResponse::Snapshot {
                                terminal_id,
                                snapshot: Some(TerminalSnapshot::full(
                                    &crate::terminal::RenderSnapshot::empty(),
                                )),
                            },
                        );
                        let ack: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
                        assert!(matches!(
                            ack.request,
                            ClientRequest::AcknowledgeRedraw { terminal_id: id, .. } if id == terminal_id
                        ));
                        if matches!(case, Case::Detach | Case::Complete) {
                            reply(&mut server_stream, ack.request_id, ServerResponse::Accepted);
                            let detach: ClientEnvelope =
                                read_frame(&mut server_stream).unwrap().unwrap();
                            assert!(matches!(
                                detach.request,
                                ClientRequest::Detach { terminal_id: id } if id == terminal_id
                            ));
                            if matches!(case, Case::Complete) {
                                reply(
                                    &mut server_stream,
                                    detach.request_id,
                                    ServerResponse::Detached,
                                );
                                let list: ClientEnvelope =
                                    read_frame(&mut server_stream).unwrap().unwrap();
                                assert_eq!(list.request, ClientRequest::ListPage { after: None });
                                reply(
                                    &mut server_stream,
                                    list.request_id,
                                    ServerResponse::ListedPage {
                                        terminals: Vec::new(),
                                        complete: true,
                                    },
                                );
                                return;
                            }
                        }
                    }
                }
                // The client cancels the unfinished exchange, handing
                // attachment cleanup back to the daemon.
                assert_eq!(server_stream.read(&mut [0; 1]).unwrap(), 0);
            });
            let mut client = ControlClient::from_stream(client_stream).unwrap();
            let knows_match = matches!(case, Case::Acknowledge | Case::Detach | Case::Complete);
            let needle = if knows_match { "" } else { "ready" };
            let start = Instant::now();
            let result = client.wait_for_text(terminal_id, needle, Duration::from_millis(250));
            let elapsed = start.elapsed();
            if matches!(case, Case::Complete) {
                assert_eq!(client.stream.read_timeout().unwrap(), Some(io_timeout()));
                assert_eq!(client.stream.write_timeout().unwrap(), Some(io_timeout()));
                assert!(client.list().unwrap().is_empty());
            }
            server.join().unwrap();
            assert!(
                elapsed < Duration::from_millis(850),
                "{case:?} used the ordinary I/O timeout: {elapsed:?}"
            );
            if knows_match {
                assert_eq!(result.unwrap().terminal_id, terminal_id);
            } else if matches!(case, Case::InvalidReplay) {
                assert!(
                    matches!(result, Err(ControlError::RequestIdMismatch { .. })),
                    "{case:?} should preserve the replay error: {result:?}"
                );
            } else {
                assert!(
                    matches!(
                        result,
                        Err(ControlError::WaitTimeout { terminal_id: actual, .. }) if actual == terminal_id
                    ),
                    "{case:?} must respect the wait deadline: {result:?}"
                );
            }
        }
    }

    #[test]
    fn window_claims_outlast_the_ordinary_reply_timeout() {
        let _budget = ordinary_budget::quick();
        let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
        let pinned = proof("presence-owner", "boot", "incarnation");
        let server = thread::spawn(move || {
            let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            write_frame(
                &mut server_stream,
                &connected_envelope(1, pinned.clone(), pinned.clone()),
            )
            .unwrap();
            let claim: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            assert!(matches!(
                claim.request,
                ClientRequest::NotificationPresence { .. }
            ));
            thread::sleep(ordinary_budget::QUICK + Duration::from_millis(500));
            write_frame(
                &mut server_stream,
                &ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: Some(claim.request_id),
                    proof: pinned,
                    message: ServerMessage::Response {
                        response: ServerResponse::Accepted,
                    },
                },
            )
            .unwrap();
        });
        let mut client = ControlClient::from_stream(client_stream).unwrap();
        client
            .notification_presence(crate::notifications::Presence {
                window: "window".into(),
                application: Default::default(),
                focused_target: None,
                sessions: Vec::new(),
                focused: None,
            })
            .unwrap();
        server.join().unwrap();
    }

    #[test]
    fn live_terminal_closes_outlast_the_ordinary_reply_timeout() {
        for checked in [false, true] {
            assert_eq!(
                public_terminal_close_exchange(checked, "late-closed").unwrap(),
                terminal::ipc::TerminalCloseResult::Closed
            );
        }
    }

    #[test]
    fn nonretired_public_terminal_closes_detach_and_preserve_the_original_outcome() {
        use terminal::ipc::TerminalCloseResult;
        assert_eq!(
            public_terminal_close_exchange(true, "active").unwrap(),
            TerminalCloseResult::Active
        );
        assert_eq!(
            public_terminal_close_exchange(true, "unknown").unwrap(),
            TerminalCloseResult::Unknown("original retained".into())
        );
        for checked in [false, true] {
            assert!(matches!(
                public_terminal_close_exchange(checked, "remote-error"),
                Err(ControlError::Remote { code: ProtocolErrorCode::TerminalUnavailable, message, retryable: true })
                    if message == "original cleanup remains unconfirmed"
            ));
        }
    }

    #[test]
    fn public_terminal_close_correlation_and_transport_errors_never_confirm_retirement() {
        for checked in [false, true] {
            for case in [
                "wrong-proof",
                "wrong-version",
                "wrong-request",
                "disconnect",
            ] {
                assert!(public_terminal_close_exchange(checked, case).is_err());
            }
        }
        assert!(matches!(
            public_terminal_close_exchange(true, "wrong-terminal"),
            Err(ControlError::UnexpectedResponse { .. })
        ));
    }

    #[test]
    fn retained_chat_close_sends_exact_source_without_attaching_and_requires_receipt() {
        let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
        let pinned = proof("session", "boot", "incarnation");
        let session = crate::chat::Session {
            id: TerminalId::new(),
            launch: crate::chat::Launch {
                provider: crate::agent::Provider::Codex,
                recipe: LaunchRecipe {
                    program: "codex".into(),
                    arguments: Vec::new(),
                    working_directory: "/fixture".into(),
                    environment: Default::default(),
                    unset_environment: Default::default(),
                },
                session_id: Some("aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa".into()),
                draft_model: None,
            },
            proof: Some(pinned.clone()),
            terminal: None,
            owned_codex_listener: None,
            native_continuity: crate::chat::NativeContinuity::Durable {
                provider_version: "0.157.1".into(),
            },
        };
        let expected = session.clone();
        let server = thread::spawn(move || {
            let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            write_frame(
                &mut server_stream,
                &connected_envelope(1, pinned.clone(), pinned.clone()),
            )
            .unwrap();
            for accepted in [false, true] {
                let request: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
                assert_eq!(
                    request.request,
                    ClientRequest::ChatCloseRetained {
                        session: expected.clone()
                    }
                );
                thread::sleep(Duration::from_millis(50));
                let message = if accepted {
                    ServerMessage::Response {
                        response: ServerResponse::Accepted,
                    }
                } else {
                    ServerMessage::Error(ProtocolError::new(
                        ProtocolErrorCode::TerminalUnavailable,
                        "Owner teardown is unconfirmed",
                        true,
                    ))
                };
                write_frame(
                    &mut server_stream,
                    &ServerEnvelope {
                        version: PROTOCOL_VERSION,
                        request_id: Some(request.request_id),
                        proof: pinned.clone(),
                        message,
                    },
                )
                .unwrap();
            }
        });
        let mut client = ControlClient::from_stream(client_stream).unwrap();
        client
            .stream
            .set_read_timeout(Some(Duration::from_millis(10)))
            .unwrap();
        assert!(matches!(
            client.close_retained_chat(session.clone()),
            Err(ControlError::Remote { .. })
        ));
        assert_eq!(client.stream.read_timeout().unwrap(), Some(IO_TIMEOUT));
        client.close_retained_chat(session).unwrap();
        assert!(client.attached_chats.is_empty());
        assert_eq!(client.stream.read_timeout().unwrap(), Some(IO_TIMEOUT));
        server.join().unwrap();
    }

    #[test]
    fn terminal_close_keeps_confirmed_completion_when_the_connection_ends() {
        for checked in [false, true] {
            for ending in ["detached", "shutdown", "eof", "closed-write"] {
                let (result, reusable) =
                    terminal_close_completion_fixture(checked, "closed", ending);
                assert!(result.is_ok(), "{checked}/{ending}: {result:?}");
                assert_eq!(reusable, ending == "detached");
            }
        }
    }

    #[test]
    fn terminal_close_preserves_unconfirmed_outcomes_and_other_detach_errors() {
        for outcome in ["active", "unknown", "refused"] {
            let (result, _) = terminal_close_completion_fixture(true, outcome, "eof");
            if outcome == "refused" {
                assert!(matches!(
                    result,
                    Err(ControlError::Remote {
                        code: ProtocolErrorCode::TerminalUnavailable,
                        ..
                    })
                ));
            } else {
                assert!(result.is_err(), "{outcome} must not become confirmed Close");
            }
        }
        for ending in [
            "proof",
            "version",
            "request-id",
            "unexpected",
            "refused",
            "timeout",
            "malformed",
        ] {
            let (result, _) = terminal_close_completion_fixture(true, "active", ending);
            match ending {
                "proof" => assert!(matches!(result, Err(ControlError::ProofMismatch))),
                "version" => assert!(matches!(
                    result,
                    Err(ControlError::UnsupportedVersion { .. })
                )),
                "request-id" => assert!(matches!(
                    result,
                    Err(ControlError::RequestIdMismatch { .. })
                )),
                "unexpected" => assert!(matches!(
                    result,
                    Err(ControlError::UnexpectedResponse { .. })
                )),
                "refused" => assert!(matches!(
                    result,
                    Err(ControlError::Remote {
                        code: ProtocolErrorCode::QueueFull,
                        ..
                    })
                )),
                "timeout" => assert!(matches!(result, Err(ControlError::ReplyTimeout { .. }))),
                "malformed" => assert!(matches!(
                    result,
                    Err(ControlError::Frame(FrameError::InvalidPayload(_)))
                )),
                _ => unreachable!(),
            }
        }
        let (result, _) = terminal_close_completion_fixture(false, "refused", "eof");
        assert!(matches!(
            result,
            Err(ControlError::Remote {
                code: ProtocolErrorCode::TerminalUnavailable,
                ..
            })
        ));
        let (result, _) = terminal_close_completion_fixture(false, "write", "eof");
        assert!(
            result.is_err(),
            "ordinary writes still require successful Detach"
        );
        for outcome in ["active", "unknown"] {
            let (result, _) = terminal_close_completion_fixture(true, outcome, "detached");
            assert!(result.is_ok(), "unchanged non-Closed result: {result:?}");
        }
    }

    /// A private framed peer exercises the public client, including attachment
    /// replay and correlation. It starts no daemon, terminal or provider.
    fn terminal_close_completion_fixture(
        checked: bool,
        outcome: &'static str,
        ending: &'static str,
    ) -> (Result<(), ControlError>, bool) {
        // The "timeout" ending waits out the ordinary budget; keep that short.
        let _budget = (ending == "timeout").then(ordinary_budget::quick);
        let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
        server_stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        server_stream
            .set_write_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let pinned = proof("close-completion", "boot", "incarnation");
        let terminal = TerminalDescriptor::relaunchable(
            TerminalId::new(),
            LaunchRecipe::shell("/fixture".into()).unwrap(),
            None,
        );
        let id = terminal.session.id;
        let (release, wait) = std::sync::mpsc::channel();
        let server = thread::spawn(move || {
            let connect: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            write_frame(
                &mut server_stream,
                &connected_envelope(connect.request_id, pinned.clone(), pinned.clone()),
            )
            .unwrap();
            let attach: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            assert!(
                matches!(attach.request, ClientRequest::Attach { terminal_id, .. } if terminal_id == id)
            );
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
                &mut server_stream,
                Some(attach.request_id),
                ServerMessage::Response {
                    response: ServerResponse::Attached { terminal },
                },
            );
            send(
                &mut server_stream,
                None,
                ServerMessage::Synchronized {
                    terminal_id: id,
                    generation: 0,
                    event_sequence: 0,
                },
            );
            let answer_list = |stream: &mut UnixStream| {
                let list: ClientEnvelope = read_frame(stream).unwrap().unwrap();
                assert_eq!(list.request, ClientRequest::ListPage { after: None });
                send(
                    stream,
                    Some(list.request_id),
                    ServerMessage::Response {
                        response: ServerResponse::ListedPage {
                            terminals: Vec::new(),
                            complete: true,
                        },
                    },
                );
            };
            let close: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            assert!(if outcome == "write" {
                matches!(close.request, ClientRequest::Input { terminal_id, ref bytes } if terminal_id == id && bytes == b"fixture")
            } else if checked {
                matches!(close.request, ClientRequest::CloseTerminalChecked { terminal_id, allow_active: true } if terminal_id == id)
            } else {
                matches!(close.request, ClientRequest::ShutdownTerminal { terminal_id } if terminal_id == id)
            });
            let message = if outcome == "refused" {
                ServerMessage::Error(ProtocolError::new(
                    ProtocolErrorCode::TerminalUnavailable,
                    "original close refused",
                    true,
                ))
            } else if checked {
                ServerMessage::Response {
                    response: ServerResponse::TerminalCloseChecked {
                        terminal_id: id,
                        outcome: match outcome {
                            "closed" => terminal::ipc::TerminalCloseResult::Closed,
                            "active" => terminal::ipc::TerminalCloseResult::Active,
                            "unknown" => terminal::ipc::TerminalCloseResult::Unknown(
                                "original custody remains".into(),
                            ),
                            _ => unreachable!(),
                        },
                    },
                }
            } else {
                ServerMessage::Response {
                    response: ServerResponse::Accepted,
                }
            };
            if ending == "closed-write" {
                // Retire the peer's read direction before the client can
                // receive success and attempt Detach; keep writing that reply.
                server_stream.shutdown(std::net::Shutdown::Read).unwrap();
            }
            send(&mut server_stream, Some(close.request_id), message);
            if outcome == "closed" {
                // Confirmed retirement already removed this subscription, so
                // the client must not send Detach however the connection ends.
                match ending {
                    "shutdown" => send(&mut server_stream, None, ServerMessage::HostShuttingDown),
                    "detached" => answer_list(&mut server_stream),
                    _ => {}
                }
                return;
            }
            let detach: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            assert_eq!(detach.request, ClientRequest::Detach { terminal_id: id });
            if ending == "eof" {
                return;
            }
            if ending == "timeout" {
                // A close's own deadline restores the ordinary budget before
                // this Detach.
                wait.recv_timeout(ordinary_budget::QUICK + Duration::from_secs(3))
                    .unwrap();
                return;
            }
            if ending == "malformed" {
                server_stream.write_all(&[0, 0, 0, 1, 255]).unwrap();
                return;
            }
            let mut reply = ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: Some(detach.request_id),
                proof: pinned.clone(),
                message: ServerMessage::Response {
                    response: ServerResponse::Detached,
                },
            };
            match ending {
                "shutdown" => {
                    reply.request_id = None;
                    reply.message = ServerMessage::HostShuttingDown;
                }
                "proof" => reply.proof = proof("replacement", "boot", "incarnation"),
                "version" => reply.version += 1,
                "request-id" => reply.request_id = Some(detach.request_id + 1),
                "unexpected" => {
                    reply.message = ServerMessage::Response {
                        response: ServerResponse::Accepted,
                    }
                }
                "refused" => {
                    reply.message = ServerMessage::Error(ProtocolError::new(
                        ProtocolErrorCode::QueueFull,
                        "detach refused",
                        true,
                    ))
                }
                "detached" => {}
                _ => unreachable!(),
            }
            write_frame(&mut server_stream, &reply).unwrap();
            if ending == "detached" {
                answer_list(&mut server_stream);
            }
        });
        let mut client = ControlClient::from_stream(client_stream).unwrap();
        if ending == "timeout" {
            client
                .stream
                .set_read_timeout(Some(Duration::from_millis(200)))
                .unwrap();
        }
        let result = if checked {
            client.close_terminal_checked(id, true).map(|actual| {
                assert_eq!(
                    actual,
                    match outcome {
                        "closed" => terminal::ipc::TerminalCloseResult::Closed,
                        "active" => terminal::ipc::TerminalCloseResult::Active,
                        "unknown" => terminal::ipc::TerminalCloseResult::Unknown(
                            "original custody remains".into()
                        ),
                        _ => unreachable!(),
                    }
                );
            })
        } else if outcome == "write" {
            client.write(id, b"fixture".to_vec())
        } else {
            client.close_terminal(id)
        };
        if ending == "timeout" {
            release.send(()).unwrap();
        }
        let reusable = ending == "detached" && client.list().unwrap().is_empty();
        server.join().unwrap();
        (result, reusable)
    }

    #[test]
    fn completed_terminal_release_allows_paired_actor_teardown() {
        let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
        let pinned = proof("session", "boot", "incarnation");
        let session = TerminalSession {
            id: TerminalId::new(),
            launch: LaunchRecipe::shell("/".into()).unwrap(),
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            transcript_path: None,
            resume_hint: None,
            continuity: TerminalContinuity::Exited {
                last_exit: crate::model::TerminalExit {
                    code: Some(0),
                    signal: None,
                    occurred_at_unix_ms: 1,
                },
            },
        };
        let expected = session.clone();
        let server = thread::spawn(move || {
            let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            write_frame(
                &mut server_stream,
                &connected_envelope(1, pinned.clone(), pinned.clone()),
            )
            .unwrap();
            let close: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            assert_eq!(
                close.request,
                ClientRequest::ReleaseCompletedTerminal {
                    session: expected.clone(),
                    allow_active: true,
                }
            );
            thread::sleep(Duration::from_millis(50));
            write_frame(
                &mut server_stream,
                &ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: Some(close.request_id),
                    proof: pinned,
                    message: ServerMessage::Response {
                        response: ServerResponse::TerminalCloseChecked {
                            terminal_id: expected.id,
                            outcome: terminal::ipc::TerminalCloseResult::Closed,
                        },
                    },
                },
            )
            .unwrap();
        });
        let mut client = ControlClient::from_stream(client_stream).unwrap();
        client
            .stream
            .set_read_timeout(Some(Duration::from_millis(10)))
            .unwrap();
        assert_eq!(
            client.release_completed_terminal(session, true).unwrap(),
            terminal::ipc::TerminalCloseResult::Closed,
        );
        assert_eq!(client.stream.read_timeout().unwrap(), Some(IO_TIMEOUT));
        server.join().unwrap();
    }

    #[test]
    fn chat_close_deadline_bounds_notifications_and_restores_read_timeout() {
        let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
        let pinned = proof("session", "boot", "incarnation");
        let chat_id = TerminalId::new();
        let server = thread::spawn(move || {
            let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            write_frame(
                &mut server_stream,
                &connected_envelope(1, pinned.clone(), pinned.clone()),
            )
            .unwrap();
            let close: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            assert_eq!(close.request, ClientRequest::ChatClose { chat_id });
            // Traffic continues longer than the complete request's budget.
            for _ in 0..100 {
                if write_frame(
                    &mut server_stream,
                    &ServerEnvelope {
                        version: PROTOCOL_VERSION,
                        request_id: None,
                        proof: pinned.clone(),
                        message: ServerMessage::ChatChanged { chat_id },
                    },
                )
                .is_err()
                {
                    break;
                }
                thread::sleep(Duration::from_millis(20));
            }
        });
        let mut client = ControlClient::from_stream(client_stream).unwrap();
        client.attached_chats.insert(chat_id);
        let started = Instant::now();
        let error = client
            .request_with_deadline(
                ClientRequest::ChatClose { chat_id },
                started + Duration::from_millis(100),
            )
            .unwrap_err();
        assert!(
            matches!(error, ControlError::ReplyTimeout { timeout, .. } if timeout <= Duration::from_millis(100))
        );
        // Sooner than the connection's own I/O timeout, which a request that
        // ignored its deadline would fall back to.
        assert!(started.elapsed() < IO_TIMEOUT);
        assert_eq!(client.stream.read_timeout().unwrap(), Some(IO_TIMEOUT));
        assert_eq!(client.stream.write_timeout().unwrap(), Some(IO_TIMEOUT));
        drop(client);
        server.join().unwrap();
    }

    fn preview_impact(pinned: HostSessionProof) -> crate::update::impact::DaemonImpact {
        crate::update::impact::DaemonImpact {
            capability: crate::terminal_ipc::ShutdownCapability {
                proof: pinned,
                token: "preview-only".into(),
                inventory_generation: 1,
                live_terminals: 0,
                background_subagents: 0,
                background_identity: String::new(),
                expires_at_unix_ms: 1,
            },
            policy: crate::update::impact::Policy::WhenIdle,
            sessions: Vec::new(),
            blockers: Vec::new(),
        }
    }

    #[test]
    fn upgrade_impact_accepts_slow_preview_without_changing_normal_rpc_timeout() {
        let _budget = ordinary_budget::quick();
        let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
        let pinned = proof("session", "boot", "incarnation");
        let expected = preview_impact(pinned.clone());
        let response = expected.clone();
        let server = thread::spawn(move || {
            let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            write_frame(
                &mut server_stream,
                &connected_envelope(1, pinned.clone(), pinned.clone()),
            )
            .unwrap();
            let request: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            assert_eq!(
                request.request,
                ClientRequest::UpgradeImpact {
                    policy: crate::update::impact::Policy::WhenIdle
                }
            );
            assert_eq!(request.proof, Some(pinned.clone()));
            // This is deliberately beyond the ordinary RPC budget.
            thread::sleep(ordinary_budget::QUICK + Duration::from_millis(100));
            write_frame(
                &mut server_stream,
                &ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: Some(request.request_id),
                    proof: pinned,
                    message: ServerMessage::Response {
                        response: ServerResponse::UpgradeImpact(response),
                    },
                },
            )
            .unwrap();
            // A preview never causes a checkpoint, replay or other operation.
            assert!(
                read_frame::<ClientEnvelope>(&mut server_stream)
                    .unwrap()
                    .is_none()
            );
        });
        let mut client = ControlClient::from_stream(client_stream).unwrap();
        assert_eq!(
            client
                .upgrade_impact(crate::update::impact::Policy::WhenIdle)
                .unwrap(),
            expected
        );
        assert_eq!(
            client.stream.read_timeout().unwrap(),
            Some(ordinary_budget::QUICK)
        );
        assert_eq!(
            client.stream.write_timeout().unwrap(),
            Some(ordinary_budget::QUICK)
        );
        drop(client);
        server.join().unwrap();
    }

    #[test]
    fn upgrade_preview_total_deadline_and_exact_reply_fences_are_preserved() {
        use std::io::Read as _;

        for case in 0..5 {
            let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
            let pinned = proof("session", "boot", "incarnation");
            let server = thread::spawn(move || {
                let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
                write_frame(
                    &mut server_stream,
                    &connected_envelope(1, pinned.clone(), pinned.clone()),
                )
                .unwrap();
                let request: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
                let mut envelope = ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: Some(request.request_id),
                    proof: pinned.clone(),
                    message: ServerMessage::Response {
                        response: ServerResponse::UpgradeImpact(preview_impact(pinned)),
                    },
                };
                match case {
                    0 => {
                        // Repeated valid unsolicited traffic cannot renew the operation.
                        envelope.request_id = None;
                        envelope.message = ServerMessage::NotificationsChanged;
                        for _ in 0..50 {
                            if write_frame(&mut server_stream, &envelope).is_err() {
                                break;
                            }
                            thread::sleep(Duration::from_millis(10));
                        }
                    }
                    1 => {
                        let bytes = postcard::to_stdvec(&envelope).unwrap();
                        server_stream
                            .write_all(&(bytes.len() as u32).to_be_bytes())
                            .unwrap();
                        for byte in bytes {
                            if server_stream.write_all(&[byte]).is_err() {
                                break;
                            }
                            thread::sleep(Duration::from_millis(10));
                        }
                    }
                    2 => {
                        envelope.request_id = Some(request.request_id + 1);
                        let _ = write_frame(&mut server_stream, &envelope);
                    }
                    3 => {
                        envelope.proof.host_incarnation = HostIncarnation::new("replacement");
                        let _ = write_frame(&mut server_stream, &envelope);
                    }
                    _ => return,
                }
                // Timing out with unread response bytes can reset a Unix
                // socket when the client closes it. Inspect the first byte
                // directly: even an incomplete replay must fail this guard,
                // rather than being hidden by a frame reader's later reset.
                let mut replay = [0];
                match server_stream.read(&mut replay) {
                    Ok(0) => {}
                    Err(error) if error.kind() == io::ErrorKind::ConnectionReset => {}
                    result => panic!("no automatic request replay (case {case}): {result:?}"),
                }
            });
            let mut client = ControlClient::from_stream(client_stream).unwrap();
            let started = Instant::now();
            let error = client
                .upgrade_impact_with_deadline(
                    crate::update::impact::Policy::WhenIdle,
                    started + Duration::from_millis(80),
                )
                .unwrap_err();
            match case {
                0 | 1 => assert!(matches!(error, ControlError::ReplyTimeout { .. })),
                2 => assert!(matches!(error, ControlError::RequestIdMismatch { .. })),
                3 => assert!(matches!(error, ControlError::ProofMismatch)),
                _ => assert!(matches!(error, ControlError::ConnectionClosed)),
            }
            // Sooner than the connection's own I/O timeout, which a request that
            // ignored its deadline would fall back to.
            assert!(started.elapsed() < IO_TIMEOUT);
            assert_eq!(client.stream.read_timeout().unwrap(), Some(IO_TIMEOUT));
            assert_eq!(client.stream.write_timeout().unwrap(), Some(IO_TIMEOUT));
            drop(client);
            server.join().unwrap();
        }
    }

    #[test]
    fn a_long_reply_deadline_reports_the_actual_budget() {
        // The deadline outlasts one ordinary budget but not two.
        const BUDGET: Duration = ordinary_budget::QUICK;
        const DEADLINE: Duration = Duration::from_millis(2100);
        let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
        let pinned = proof("session", "boot", "incarnation");
        let server = thread::spawn(move || {
            let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            write_frame(
                &mut server_stream,
                &connected_envelope(1, pinned.clone(), pinned),
            )
            .unwrap();
            let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            // No response: the client must enforce its complete deadline.
            assert!(
                read_frame::<ClientEnvelope>(&mut server_stream)
                    .unwrap()
                    .is_none()
            );
        });
        // The reported budget tells the full deadline apart from a single
        // read's ordinary budget; a client that enforced neither never returns.
        let error = crate::test_timing::returns("a request with a long deadline", move || {
            let _budget = ordinary_budget::quick();
            let mut client = ControlClient::from_stream(client_stream).unwrap();
            client
                .request_with_deadline(
                    ClientRequest::ListPage { after: None },
                    Instant::now() + DEADLINE,
                )
                .unwrap_err()
        });
        assert!(
            matches!(&error, ControlError::ReplyTimeout { timeout, .. } if *timeout > BUDGET && *timeout <= DEADLINE),
            "{error}"
        );
        assert!(
            error
                .to_string()
                .contains("the daemon did not answer within 2 s"),
            "{error}"
        );
        server.join().unwrap();
    }

    #[test]
    fn request_deadline_bounds_a_full_socket_write_buffer() {
        let (mut client_stream, _held_server) = UnixStream::pair().unwrap();
        client_stream.set_nonblocking(true).unwrap();
        loop {
            match client_stream.write(&[0; 8192]) {
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) => panic!("fill socket: {error}"),
            }
        }
        client_stream.set_nonblocking(false).unwrap();
        let started = Instant::now();
        let error = write_frame(
            &mut DeadlineWriter::new(&mut client_stream, started + Duration::from_millis(20)),
            &ClientRequest::Agent {
                authority: crate::agent_execution::Authority::default(),
                operation: crate::agent_execution::Operation::PeekInbox(
                    crate::agent_execution::mailbox::Inbox {
                        all: false,
                        replies_to: None,
                    },
                ),
            },
        )
        .unwrap_err();
        assert!(matches!(error, FrameError::Io(error)
            if matches!(error.kind(), io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock)));
        // Sooner than the connection's own I/O timeout, which a request that
        // ignored its deadline would fall back to.
        assert!(started.elapsed() < IO_TIMEOUT);
    }

    #[test]
    fn response_deadline_bounds_partial_frame_reads() {
        let (mut client_stream, mut server_stream) = UnixStream::pair().unwrap();
        let server = thread::spawn(move || {
            for byte in 100_u32.to_be_bytes().into_iter().chain([0; 100]) {
                if server_stream.write_all(&[byte]).is_err() {
                    break;
                }
                thread::sleep(Duration::from_millis(20));
            }
        });
        let started = Instant::now();
        let error = read_frame::<ServerEnvelope>(&mut DeadlineReader::new(
            &mut client_stream,
            started + Duration::from_millis(100),
        ))
        .unwrap_err();
        assert!(matches!(error, FrameError::Io(error)
            if matches!(error.kind(), io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock)));
        // Sooner than the connection's own I/O timeout, which a request that
        // ignored its deadline would fall back to.
        assert!(started.elapsed() < IO_TIMEOUT);
        drop(client_stream);
        server.join().unwrap();
    }

    /// The daemon says why it is dropping a connection in an untagged error;
    /// the request that error interrupts reports it rather than a stray frame.
    #[test]
    fn an_untagged_daemon_error_fails_the_pending_request_with_its_reason() {
        let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
        let pinned = proof("session", "boot", "incarnation");
        let peer_proof = pinned.clone();
        let server = thread::spawn(move || {
            let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            write_frame(
                &mut server_stream,
                &connected_envelope(1, peer_proof.clone(), peer_proof.clone()),
            )
            .unwrap();
            let _: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            write_frame(
                &mut server_stream,
                &ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: None,
                    proof: peer_proof,
                    message: ServerMessage::Error(ProtocolError::new(
                        ProtocolErrorCode::QueueFull,
                        "client delivery queue overflowed",
                        true,
                    )),
                },
            )
            .unwrap();
        });

        let mut client = ControlClient::from_stream(client_stream).unwrap();
        assert!(matches!(
            client.list_chats(),
            Err(ControlError::ConnectionRejected {
                code: ProtocolErrorCode::QueueFull,
                retryable: true,
                ..
            })
        ));
        server.join().unwrap();
    }
}
