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
    model::{DaemonRun, HostSessionProof, TerminalId, TerminalSession},
    terminal::{
        self, TerminalSpawnOptions,
        ipc::{
            ClientEnvelope, ClientRequest, FrameError, OLDEST_PROTOCOL, PROTOCOL_VERSION,
            ProtocolError, ProtocolErrorCode, ResumeCursor, SHUTDOWN_VERSION, SUPPRESS_GRID_REPLAY,
            ServerEnvelope, ServerMessage, ServerResponse, ShutdownCapability, ShutdownOperation,
            ShutdownOutcome, ShutdownPreflight, TerminalDescriptor, TerminalSnapshot,
            TerminalVisibility,
            client_session::{DeadlineReader, DeadlineWriter, connect_until},
            write_frame,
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
mod takeover;
#[cfg(feature = "ui")]
pub(crate) use takeover::daemon_is_coming;
pub use takeover::{Pauses, Redial, TAKEOVER, daemon_returns, takeover_time};
pub mod transcript_output;
mod typing;
pub use typing::TypedOnce;

#[cfg(test)]
use crate::terminal_ipc::read_frame;
#[cfg(test)]
use handshake::HandshakePolicy;
#[cfg(target_os = "linux")]
pub use launch::tell_desktop;
#[cfg(all(feature = "ui", target_os = "linux"))]
pub(crate) use launch::ui_recovery_deadline;
#[cfg(feature = "ui")]
#[doc(hidden)]
pub use launch::window_program;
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
/// A stop waits for an answer that is just being given, and an update meanwhile
/// has the next daemon wait once more.
const ANSWERERS_TIMEOUT: Duration = Duration::from_secs(25);
/// A complete paged inventory shares this budget, even while every page advances.
const TERMINAL_LIST_TIMEOUT: Duration = Duration::from_secs(30);

/// How long the daemon lets a provider binary download while it keeps moving.
pub const RELEASE_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(60 * 60);
/// Maintenance can download and verify a full provider binary before replying.
const PROVIDER_MAINTENANCE_TIMEOUT: Duration =
    RELEASE_DOWNLOAD_TIMEOUT.saturating_add(Duration::from_secs(5 * 60));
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
// A page of a conversation's transcript can need its whole file read, which for
// one of hundreds of megabytes takes longer than an ordinary reply.
const TRANSCRIPT_TIMEOUT: Duration = Duration::from_secs(60);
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
/// How often to ask whether a conversation has changed accounts yet.
const MOVE_POLL: Duration = Duration::from_millis(250);
const SNAPSHOT_RETRY_INTERVAL: Duration = Duration::from_millis(25);
/// A device streams the attachment replay, potentially including a full grid
/// and event history, over SSH. Keep the whole command bounded on that link.
const DEVICE_SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(30);
const WAIT_POLL_INTERVAL: Duration = Duration::from_millis(100);
/// How long a handshake with a device's daemon waits for its first answer,
/// which crosses SSH and may start the daemon.
pub const REMOTE_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);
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
    #[error("{}", unanswered(*timeout))]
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
    /// The daemon went away after it had the request, which another can't
    /// simply be asked: see [`ControlClient::outlasting`].
    #[error("The background service went away before it answered")]
    Unacknowledged(#[source] Box<ControlError>),
    /// An automation request was approved or declined, and only the read of
    /// its receipt failed.
    #[error("Your decision was saved, but its receipt couldn't be read.")]
    ReceiptUnread(#[source] Box<ControlError>),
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
    /// The daemon's own words. A request's code means nothing to a person, and
    /// beside a wait-and-retry sentence it looks like a fault.
    #[error("{}", remote_display(*.code, .message))]
    Remote {
        code: ProtocolErrorCode,
        message: String,
        retryable: bool,
    },
    #[error("The background service closed the connection: {message}")]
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
    #[error("This terminal couldn't be read within {}. Try again. (timed out {phase})", reply_budget(*budget))]
    SnapshotTimeout {
        phase: &'static str,
        budget: Duration,
    },
    #[error("The list of terminals took too long to arrive. Try again.")]
    TerminalListTimeout,
    #[error("the daemon returned a terminal list page that does not follow the previous one")]
    StalledListPage,
    #[cfg(feature = "ui")]
    #[error("the window could not keep up with changes while it waited for the background service")]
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

/// Whether a refusal is a stopping daemon's, which refuses nearly everything
/// until its chats and terminals have closed.
pub fn is_daemon_stopping(code: ProtocolErrorCode, message: &str) -> bool {
    code == ProtocolErrorCode::TerminalUnavailable
        && message.starts_with(crate::terminal_ipc::DAEMON_STOPPING)
}

/// Whether a refusal is that of a daemon that has yet to finish taking over
/// from another, given before it did anything.
fn is_daemon_taking_over(code: ProtocolErrorCode, message: &str) -> bool {
    code == ProtocolErrorCode::TerminalUnavailable
        && message == crate::terminal_ipc::DAEMON_TAKING_OVER
}

/// Whether the daemon wrote this refusal for the person to act on. Its other
/// answers may pass on a store, file or parse error in that error's own words.
pub fn written_for_a_person(code: ProtocolErrorCode, message: &str, retryable: bool) -> bool {
    Refusal::from_class(crate::terminal_ipc::FailureClass::new(code, retryable)).is_some()
        || crate::agent_execution::concurrency::LimitReached::recognize(message, retryable)
            .is_some()
        || code == ProtocolErrorCode::DaemonShutdownCommitted
        || is_daemon_stopping(code, message)
        || crate::terminal_ipc::says_disk_is_full(message)
}

/// What the daemon said when it refused a request. The code it came with is
/// for programs: the CLI's JSON details carry it.
pub fn remote_display(code: ProtocolErrorCode, message: &str) -> String {
    if message.trim().is_empty() {
        format!("The background service refused the request without saying why ({code:?}).")
    } else {
        message.to_owned()
    }
}

impl ControlError {
    /// Whether an established socket closed while sending or receiving a frame.
    pub fn is_connection_closed(&self) -> bool {
        match self {
            Self::ConnectionClosed => true,
            Self::NotSent(error) | Self::Unacknowledged(error) => error.is_connection_closed(),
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

    /// Whether the daemon may have carried the request out although it never
    /// answered. Nothing here says whether it did, so a command that hands
    /// work over must not tell its caller simply to run it again.
    pub fn may_have_been_carried_out(&self) -> bool {
        match self {
            Self::NotSent(_) => false,
            Self::ReplyTimeout { .. } | Self::Unacknowledged(_) => true,
            _ => self.is_connection_closed(),
        }
    }

    /// Whether one daemon is taking over from another: the one this connection
    /// reached is stopping or gone, or is the next and has yet to finish. What
    /// was asked can be asked again of the one that takes over.
    pub fn is_daemon_changing(&self) -> bool {
        match self {
            Self::Connect(_) => true,
            Self::NotSent(error) | Self::Unacknowledged(error) => error.is_daemon_changing(),
            Self::Remote { code, message, .. } | Self::ConnectionRejected { code, message, .. } => {
                *code == ProtocolErrorCode::DaemonShutdownCommitted
                    || is_daemon_stopping(*code, message)
                    || is_daemon_taking_over(*code, message)
            }
            _ => self.is_connection_closed(),
        }
    }

    /// Whether the daemon refused before it did anything because it is still
    /// taking up the sessions an earlier one left. The same daemon does what
    /// was asked once it is done with them.
    ///
    /// [`Self::ConnectionRejected`] answers no request in particular, so it
    /// doesn't say that of one.
    pub fn is_taking_over(&self) -> bool {
        matches!(
            self,
            Self::Remote { code, message, retryable: true }
                if is_daemon_taking_over(*code, message)
        )
    }

    /// Whether the connection to the daemon or remote device was lost, timed
    /// out, or reached a daemon that is stopping or updating before answering.
    pub fn is_transport_loss(&self) -> bool {
        match self {
            Self::Connect(_)
            | Self::Configure(_)
            | Self::ConnectionClosed
            | Self::ConnectionRejected { .. }
            | Self::Frame(FrameError::Io(_))
            | Self::Remote {
                code: ProtocolErrorCode::StartupRecoveryHeld,
                ..
            } => true,
            Self::NotSent(inner) | Self::Unacknowledged(inner) => inner.is_transport_loss(),
            #[cfg(feature = "ui")]
            Self::DeviceReadTimeout => true,
            _ => self.is_daemon_changing() || is_timeout_error(self),
        }
    }

    /// Whether this is proof that a daemon that leaves, or one that has yet to
    /// finish taking over, did nothing of the request. Only then can a change
    /// be asked for again.
    ///
    /// This is the one place that decides so. [`ServerMessage::HostShuttingDown`]
    /// is no proof: a daemon says it to every connection first, and then still
    /// finishes what it has begun. A last word that does promise that nothing
    /// unanswered was taken belongs here.
    fn is_turned_away(&self) -> bool {
        match self {
            Self::NotSent(_) => true,
            Self::Remote { code, message, .. } => {
                *code == ProtocolErrorCode::DaemonShutdownCommitted
                    || is_daemon_stopping(*code, message)
                    || is_daemon_taking_over(*code, message)
            }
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
    pub fn reason(&self) -> String {
        match self {
            Self::Remote { message, .. } => message.clone(),
            other => other.to_string(),
        }
    }

    /// [`Self::reason`] for a command, or a pane that shows nothing else. A
    /// window recognizes a lost connection by the transport's words and
    /// explains it in its own; on a terminal they would be all there is, and
    /// say nothing of what became of the request.
    pub fn told(&self) -> String {
        match self {
            Self::NotSent(error) if error.is_connection_closed() => {
                "The background service went away before it got this".into()
            }
            Self::NotSent(error) => error.told(),
            Self::Connect(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                ) =>
            {
                "The background service isn't running, or isn't ready to answer yet".into()
            }
            error if error.is_connection_closed() => {
                "The background service went away before it answered".into()
            }
            error => error.reason(),
        }
    }
}

#[derive(Clone, Copy)]
enum RequestDeadline {
    Request(Instant),
    /// Waits without a read timeout for the person to answer an approval
    /// prompt; writing the request still uses normal [`io_timeout`], and
    /// daemon exit still surfaces immediately on EOF.
    AwaitApproval,
    TerminalList(Instant),
    TerminalAttachment(Instant),
    WindowObservation(Instant),
    DeviceProof(Instant),
    #[cfg(feature = "ui")]
    DeviceRead(Instant),
}

impl RequestDeadline {
    fn end(self) -> Option<Instant> {
        match self {
            Self::AwaitApproval => None,
            Self::Request(end)
            | Self::TerminalList(end)
            | Self::TerminalAttachment(end)
            | Self::WindowObservation(end)
            | Self::DeviceProof(end) => Some(end),
            #[cfg(feature = "ui")]
            Self::DeviceRead(end) => Some(end),
        }
    }
}

/// Why a request a person is waiting on did not complete, separating the
/// daemon's refusals before it did anything, after which the same request may
/// be sent again, and reply timeouts after the request reached the daemon from
/// every other failure.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RequestError {
    #[error(transparent)]
    Refused(Refusal),
    /// The request reached the background service, which had not answered when
    /// the wait ended; the work may still be running and finish on its own.
    #[error("{0}")]
    TimedOut(String),
    #[error("{0}")]
    Failed(String),
}

impl RequestError {
    /// Classifies an error that happened before the request was sent (such as
    /// connecting or authenticating), so a timeout there is never reported as
    /// work still running on the daemon.
    pub fn before_send(error: ControlError) -> Self {
        match error.refusal() {
            Some(refusal) => Self::Refused(refusal),
            None => Self::Failed(error.reason()),
        }
    }
}

impl From<ControlError> for RequestError {
    fn from(error: ControlError) -> Self {
        match error.refusal() {
            Some(refusal) => Self::Refused(refusal),
            None if matches!(error, ControlError::ReplyTimeout { .. }) => {
                Self::TimedOut(error.reason())
            }
            None => Self::Failed(error.reason()),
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
            Self::Busy => "The background service was busy finishing another operation",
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
    run: DaemonRun,
    /// The envelope version this connection speaks: the daemon's own when that
    /// is older than `PROTOCOL_VERSION`.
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
    /// Native chats this connection has attached to, whose change and activity
    /// notifications the daemon interleaves with responses.
    ///
    /// Attaching is only how this client earns the right to close a chat; it
    /// reads nothing from the chat's notifications, so they are dropped. The
    /// daemon can send one it was already preparing after it answers a Detach
    /// or a close, such as the chat's usage limit, so an ID is remembered for
    /// the connection's lifetime, as `terminal_streams` are.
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
    /// The way to the daemon that takes over, on a connection that outlasts
    /// its own: see [`Self::outlasting`].
    redial: Option<Redial>,
    /// What closes this connection from here. Once cancelled, its end says
    /// nothing about the daemon's health.
    #[cfg(feature = "ui")]
    given_up: Option<crate::process::CancellationToken>,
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
            .field("run", &self.run)
            .field("protocol", &self.protocol)
            .finish_non_exhaustive()
    }
}

pub fn connect_control_socket(path: &Path, timeout: Duration) -> io::Result<UnixStream> {
    connect_until(path, Instant::now() + timeout, || false)
}

/// How long a window waits for the device to answer one device operation.
pub const DEVICE_OPERATION_DEADLINE: Duration = Duration::from_secs(120);

/// The same for archiving an account, which copies all of its saved chats and
/// goes on once it has begun, whoever waits.
const ACCOUNT_ARCHIVE_DEADLINE: Duration = Duration::from_secs(30 * 60);

/// The same for the first part of a file, which the device sends only once it
/// has read the whole file for its digest. A slow disk holding a video or a
/// disk image needs far more than [`DEVICE_OPERATION_DEADLINE`], and a retry
/// would start over. A device that is gone still ends the wait sooner: its
/// connection closes.
pub(crate) const FILE_DIGEST_DEADLINE: Duration = Duration::from_secs(30 * 60);

/// How long to wait for the device to answer `operation`.
fn device_operation_patience(operation: &crate::device_service::Operation) -> Duration {
    use crate::account::remote::Operation as Account;
    use crate::device_service::Operation;
    match operation {
        Operation::AccountLifecycle {
            operation: Account::Archive { .. },
        } => ACCOUNT_ARCHIVE_DEADLINE,
        Operation::ReadFilePart(part) if part.offset == 0 => FILE_DIGEST_DEADLINE,
        _ => DEVICE_OPERATION_DEADLINE,
    }
}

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
        &self.run.proof
    }

    /// Which run of the daemon answers this connection. Anything it said that
    /// only its memory backs holds for this run alone.
    pub fn run(&self) -> &DaemonRun {
        &self.run
    }

    /// Whether this connection negotiated the optional daemon operation.
    pub fn supports(&self, capability: crate::terminal_ipc::capabilities::Capability) -> bool {
        self.capabilities.contains(capability)
    }

    /// What this connection and its daemon both understand.
    #[cfg(any(
        feature = "ui",
        all(any(test, feature = "test-support"), feature = "host")
    ))]
    pub(crate) fn capabilities(&self) -> crate::terminal_ipc::capabilities::Capabilities {
        self.capabilities
    }

    /// As if the daemon predated `capability`.
    #[cfg(all(any(test, feature = "test-support"), feature = "host"))]
    pub fn forget_capability(&mut self, capability: crate::terminal_ipc::capabilities::Capability) {
        self.capabilities = self.capabilities.without(capability);
    }

    /// The stream and daemon of a connection that has asked nothing since its
    /// handshake, for a client that goes on in a way of its own, as a native
    /// chat does, without connecting and handshaking again. It speaks
    /// [`Self::protocol`].
    ///
    /// Panics if anything was asked on it: a reply or notification it read
    /// would be lost to the new owner.
    pub fn into_handshaken_stream(self) -> (UnixStream, DaemonRun) {
        assert_eq!(
            self.next_request_id, 2,
            "the connection has already sent a request"
        );
        let turn = self.run.turn;
        let (stream, proof, _) = self.into_unsubscribed_stream();
        (stream, DaemonRun { proof, turn })
    }

    /// Hand over a connection after ordinary round trips. The new owner keeps
    /// the request sequence and speaks [`Self::protocol`] on it, and must
    /// subscribe itself.
    #[doc(hidden)]
    pub fn into_unsubscribed_stream(self) -> (UnixStream, HostSessionProof, u64) {
        assert!(
            self.protocol >= OLDEST_PROTOCOL
                && self.observed.is_empty()
                && self.observed_model.is_empty()
                && self.observed_notifications.is_empty()
                && self.mobile_watch.is_none()
                && self.observed_work.is_none()
                && self.observed_conversation.is_none()
                && self.attached_chats.is_empty()
                && self.terminal_streams.is_empty(),
            "only an unsubscribed connection to a daemon in this build's range can be handed over"
        );
        (self.stream, self.run.proof, self.next_request_id)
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

    pub fn protocol(&self) -> u16 {
        self.protocol
    }

    /// Whether the daemon searches its providers' histories and goes on with
    /// a conversation in one ([`crate::agent_execution::Destination::Saved`]).
    pub fn continues_saved_conversations(&self) -> bool {
        self.protocol >= terminal::ipc::SAVED_CONVERSATIONS
    }

    /// Whether the daemon stores a file sent to it in parts
    /// ([`crate::device_service::Operation::StageFilePart`]).
    pub fn stages_files(&self) -> bool {
        self.protocol >= terminal::ipc::FILE_STAGING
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
        let reply = self.request_strict(ClientRequest::Authenticate {
            authority: authority.clone(),
        })?;
        Self::expect_authenticated(reply)?;
        if let Some(redial) = &mut self.redial {
            redial.act_for(authority);
        }
        Ok(())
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

    /// Closes this connection when `cancel` is cancelled, for as long as the
    /// answer is held: the wait here ends, and the daemon learns that nobody
    /// waits any more.
    #[cfg(feature = "ui")]
    pub(crate) fn hang_up_on<'token>(
        &mut self,
        cancel: &'token crate::process::CancellationToken,
    ) -> Result<crate::process::CancellationWaker<'token>, ControlError> {
        let connection = self.stream.try_clone().map_err(ControlError::Configure)?;
        self.given_up = Some(cancel.clone());
        Ok(cancel.hang_up(connection))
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

    /// Reads or changes which phones the person allowed, or asks what this
    /// connection's phone may do. `None` when the daemon is from before it
    /// kept that.
    pub fn phone_access(
        &mut self,
        request: crate::mobile::access::Request,
    ) -> Result<Option<crate::mobile::access::Reply>, ControlError> {
        self.request_named(request)
    }

    /// Waits for as long as the daemon keeps this connection open.
    pub fn wait_until_closed(mut self) {
        if self.stream.set_read_timeout(None).is_ok() {
            while self.read_envelope().is_ok() {}
        }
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
        use terminal::ipc::{
            capabilities::Capability,
            named::{MobileSessions, MobileSessionsV2},
        };
        if !self.supports(Capability::ChatAnswerPending) {
            return Ok(None);
        }
        self.stream
            .set_read_timeout(Some(io_timeout()))
            .map_err(ControlError::Configure)?;
        let sessions = if self.supports(Capability::MobileSessionsV2) {
            self.request_named(MobileSessionsV2)?.map(|reply| reply.0)
        } else {
            self.request_named(MobileSessions)?.map(|reply| reply.0)
        };
        Ok(sessions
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
                message: "The cagents background service there can't take an answer outside its chat; update it".into(),
                retryable: false,
            }),
        }
    }

    /// Whether this daemon takes [`Self::answer_pending`] and tells which
    /// requests it takes them for, with either session read.
    pub fn answers_pending(&self) -> bool {
        use terminal::ipc::capabilities::Capability;
        self.supports(Capability::ChatAnswerPending)
            && (self.supports(Capability::MobileSessionsV2)
                || self.supports(Capability::MobileSessions)
                || self.supports(Capability::ChatPendingRequests))
    }

    /// Whether this daemon says how conversations that ran out of usage go on,
    /// and takes the person's word on it ([`Self::limit_waits`]).
    pub fn tells_limit_waits(&self) -> bool {
        self.supports(terminal::ipc::capabilities::Capability::LimitWaits)
    }

    /// Whether this daemon can say what became of a message whose answer was
    /// lost ([`Self::chat_sent`]).
    pub fn tells_what_was_sent(&self) -> bool {
        self.supports(terminal::ipc::capabilities::Capability::ChatSent)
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
                ServerMessage::CandidatesChanged => {
                    return Ok(crate::notifications::Update::CandidatesChanged);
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

    /// Opens a file in an editor pane beside the caller's own pane, or shows
    /// the line in an editor pane of the channel that already shows the file.
    pub fn open_file(
        &mut self,
        request: crate::workspace_model::FileOpen,
    ) -> Result<crate::workspace_model::FileOpened, ControlError> {
        if self.protocol() < terminal::ipc::FILE_OPENS {
            return Err(ControlError::UnsupportedVersion {
                actual: self.protocol(),
            });
        }
        match self.request_strict(ClientRequest::OpenFile(request))? {
            ServerResponse::FileOpened(opened) => Ok(*opened),
            response => Err(unexpected_response("an opened file", &response)),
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

    /// Like [`Self::browser`], but waits without the short read timeout when
    /// a sandboxed session's request asks the person for approval.
    pub fn browser_awaiting_approval(
        &mut self,
        request: crate::browser_agent::Request,
    ) -> Result<crate::browser_agent::Reply, ControlError> {
        match self.request_until(
            ClientRequest::Browser(request),
            None,
            RequestDeadline::AwaitApproval,
        )? {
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
    /// The answer names a conversation that `session` doesn't.
    pub fn capture_chat_snapshot(
        &mut self,
        session: crate::chat::Session,
    ) -> Result<crate::chat::Snapshot, ControlError> {
        let id = session.id;
        let first = self.attached_chats.insert(id);
        let result = match self.request_strict(ClientRequest::ChatAttach {
            session: session.clone(),
        }) {
            Ok(ServerResponse::ChatAttached {
                session: attached,
                snapshot,
            }) if is_asked_chat(&attached, &session) => Ok(snapshot),
            Ok(response) => Err(unexpected_response(
                "the reviewed chat's history",
                &response,
            )),
            Err(error @ ControlError::Remote { .. }) => {
                if first {
                    self.attached_chats.remove(&id);
                }
                return Err(error);
            }
            Err(error) => return Err(error),
        };
        match self.request_strict(ClientRequest::ChatDetach { chat_id: id }) {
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
        let first = self.attached_chats.insert(chat_id);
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
                if first {
                    self.attached_chats.remove(&chat_id);
                }
                return Err(ChatCloseError::not_sent(error));
            }
            Err(error) => return Err(ChatCloseError::not_sent(error)),
        };
        // The daemon answered without closing the chat, so the connection is
        // still in step and can stop its notifications.
        if matches!(
            &closed,
            Err(ControlError::Remote { .. } | ControlError::UnexpectedResponse { .. })
        ) {
            let _ = self.request_strict(ClientRequest::ChatDetach { chat_id });
        }
        closed.map_err(|error| ChatCloseError { error, sent })
    }

    /// Closes the conversation that ran as `chat_id` where it went when it
    /// changed accounts by itself, waiting for a move that is under way. One
    /// the daemon moved nowhere is refused, and stays as it is. Also returns
    /// whether it was on its way: refused after that, it runs where it did.
    pub fn close_moved_chat(
        &mut self,
        chat_id: crate::model::TerminalId,
    ) -> (Result<(), ControlError>, bool) {
        let mut waited = false;
        let until = Instant::now() + RETAINED_CHAT_CLOSE_TIMEOUT;
        loop {
            let closed = self.request_with_deadline(
                ClientRequest::ChatClose { chat_id },
                Instant::now() + CHAT_CLOSE_TIMEOUT,
            );
            let closed = match closed {
                Ok(ServerResponse::ChatClosed { .. }) => Ok(()),
                Ok(response) => Err(unexpected_response("a native chat close", &response)),
                Err(error) if error.is_daemon_busy() && Instant::now() < until => {
                    waited = true;
                    std::thread::sleep(MOVE_POLL);
                    continue;
                }
                Err(error) => Err(error),
            };
            return (closed, waited);
        }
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
        self.spawn_with_deadline(
            session,
            options,
            RequestDeadline::Request(Instant::now() + TERMINAL_SPAWN_REPLY_TIMEOUT),
        )
    }

    /// Like [`Self::spawn`], but waits without the short reply timeout when a
    /// sandboxed session asks the person to approve starting the terminal.
    pub fn spawn_awaiting_approval(
        &mut self,
        session: TerminalSession,
        options: TerminalSpawnOptions,
    ) -> Result<TerminalDescriptor, ControlError> {
        self.spawn_with_deadline(session, options, RequestDeadline::AwaitApproval)
    }

    fn spawn_with_deadline(
        &mut self,
        session: TerminalSession,
        options: TerminalSpawnOptions,
        deadline: RequestDeadline,
    ) -> Result<TerminalDescriptor, ControlError> {
        let expected = session.id;
        let response = self.request_until(
            ClientRequest::Spawn { session, options },
            Some(expected),
            deadline,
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
        let response = self.request_attached_with_deadline(
            ClientRequest::CompletePendingTerminal {
                pane,
                terminal_id,
                options,
            },
            terminal_id,
            // It starts the terminal, as `spawn` does.
            Instant::now() + TERMINAL_SPAWN_REPLY_TIMEOUT,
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

    pub fn abandon_exited_terminal(
        &mut self,
        session: crate::model::TerminalSession,
        basis: Option<crate::workspace_model::views::TerminalRemovalBasis>,
        capture: Option<crate::workspace_model::views::CapturedTerminalSource>,
    ) -> Result<terminal::ipc::TerminalCloseResult, ControlError> {
        if self.protocol() < terminal::ipc::UNCONFIRMED_TERMINAL_CLEANUP {
            return Err(ControlError::Remote {
                code: ProtocolErrorCode::InvalidRequest,
                message: "This background service predates leaving exited terminal processes running; restart it after updating".into(),
                retryable: false,
            });
        }
        let id = session.id;
        match self.request_with_deadline(
            ClientRequest::AbandonExitedTerminal {
                session,
                basis,
                capture,
            },
            Instant::now() + CHAT_CLOSE_TIMEOUT,
        )? {
            ServerResponse::TerminalCloseChecked {
                terminal_id,
                outcome,
            } if terminal_id == id => Ok(outcome),
            response => Err(unexpected_response("abandon exited terminal", &response)),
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
        if timeout.is_zero() || Instant::now() >= deadline {
            return Err(ControlError::WaitTimeout {
                terminal_id,
                text: text.to_owned(),
            });
        }
        let remote = crate::device::is_remote() || crate::device::is_bridge_stream(&self.stream);
        let timed_out = |error: &ControlError| {
            matches!(error, ControlError::WaitTimeout { .. })
                || terminal_attachment_timed_out(error, deadline)
        };
        let step_deadline = || {
            if remote {
                let poll_limit = Instant::now() + io_timeout();
                (deadline.min(poll_limit), deadline < poll_limit)
            } else {
                (deadline, true)
            }
        };
        let map_step_timeout = |truncated: bool, error: ControlError| {
            if is_timeout_error(&error) && truncated {
                ControlError::WaitTimeout {
                    terminal_id,
                    text: text.to_owned(),
                }
            } else {
                error
            }
        };
        let budget = Some(RequestDeadline::TerminalAttachment(deadline));
        let result = (|| {
            let (attach_deadline, attach_truncated) = step_deadline();
            self.attach_and_synchronize_before(terminal_id, Some(attach_deadline))
                .map_err(|error| map_step_timeout(attach_truncated, error))?;
            let (visible_deadline, visible_truncated) = step_deadline();
            let result = self
                .expect_accepted_before(
                    ClientRequest::SetVisibility {
                        terminal_id,
                        visibility: TerminalVisibility::Visible,
                    },
                    terminal_id,
                    Some(RequestDeadline::TerminalAttachment(visible_deadline)),
                )
                .map_err(|error| map_step_timeout(visible_truncated, error))
                .and_then(|()| self.wait_attached(terminal_id, text, deadline, remote));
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
            if matches!(error, ControlError::WaitTimeout { .. }) {
                self.close_terminal_connection();
                error
            } else if timed_out(&error) {
                // A request or frame may still be in flight. Dropping the
                // connection lets the daemon release all of its attachments.
                self.close_terminal_connection();
                if remote {
                    error
                } else {
                    ControlError::WaitTimeout {
                        terminal_id,
                        text: text.to_owned(),
                    }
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

    /// Like [`Self::daemon_status`], bounded by `deadline`.
    pub fn daemon_status_before(
        &mut self,
        deadline: Instant,
    ) -> Result<terminal::ipc::DaemonStatus, ControlError> {
        if self.protocol() < terminal::ipc::DAEMON_STATUS_PROTOCOL {
            return Err(ControlError::UnsupportedVersion {
                actual: self.protocol(),
            });
        }
        match self.request_with_deadline(ClientRequest::DaemonStatus, deadline)? {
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

    /// The open candidates of every project, newest first; `None` from a peer
    /// that can't filter its list. One filed from a submodule or a repository
    /// nested in a worktree belongs to a project of its own, so whoever asks
    /// about a worktree compares paths.
    pub fn open_candidates(
        &mut self,
    ) -> Result<Option<Vec<crate::candidates::Candidate>>, ControlError> {
        let filter = crate::candidates::ListFilter {
            project: None,
            state: Some(crate::candidates::ListState::Active),
            has_pull_request: None,
        };
        let mut open = Vec::new();
        let mut before = None;
        loop {
            let limit = crate::candidates::MAX_LIMIT;
            let Some(page) = self.list_candidates(filter.clone(), before, limit)? else {
                return Ok(None);
            };
            open.extend(page.rows.into_iter().map(|row| row.candidate));
            before = page.earlier;
            if before.is_none() {
                return Ok(Some(open));
            }
        }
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
        remote: bool,
    ) -> Result<RenderedSnapshot, ControlError> {
        while Instant::now() < deadline {
            let (poll, truncated_by_deadline) = if remote {
                let poll_limit = Instant::now() + io_timeout();
                (deadline.min(poll_limit), deadline < poll_limit)
            } else {
                (deadline, true)
            };
            let map_timeout = |error: ControlError| {
                if is_timeout_error(&error) && truncated_by_deadline {
                    ControlError::WaitTimeout {
                        terminal_id,
                        text: text.to_owned(),
                    }
                } else {
                    error
                }
            };
            if let Some(snapshot) = self
                .request_snapshot(terminal_id, poll)
                .map_err(map_timeout)?
            {
                if snapshot.text.contains(text) {
                    if Instant::now() >= deadline {
                        break;
                    }
                    return Ok(snapshot);
                }
                self.acknowledge_snapshot(&snapshot, poll)
                    .map_err(map_timeout)?;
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
                ServerMessage::HostShuttingDown => return Err(ControlError::ConnectionClosed),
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

    /// Has the daemon reconnect `terminal_id` if it is the console of an agent
    /// it holds, which it lists only from then on. A terminal the daemon does
    /// not have is left alone.
    pub fn reconnect_held_console(&mut self, terminal_id: TerminalId) -> Result<(), ControlError> {
        // It starts the console, so it can take as long as a spawn.
        let deadline = Instant::now() + TERMINAL_SPAWN_REPLY_TIMEOUT;
        let response = match self.request_attached_before(
            ClientRequest::Attach {
                terminal_id,
                after_generation: 0,
                after_event_sequence: 0,
            },
            terminal_id,
            Some(RequestDeadline::Request(deadline)),
        ) {
            Err(ControlError::Remote {
                code: ProtocolErrorCode::TerminalNotFound,
                ..
            }) => return Ok(()),
            response => response?,
        };
        let ServerResponse::Attached { .. } = response else {
            return Err(unexpected_response("a terminal attachment", &response));
        };
        self.terminal_streams.insert(terminal_id);
        let replayed = self
            .read_attachment_replay_before(terminal_id, Some(deadline))
            .and_then(|_| self.restore_read_timeout());
        self.finish_attachment(terminal_id, replayed)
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

    /// Refuses a prompt that `authority`'s session would give an agent on the
    /// selected device, where its daemon would show it as the person's own:
    /// one from before it told a linked computer's prompts apart.
    pub fn check_follow_up(&self, authority: &Authority) -> Result<(), ControlError> {
        use crate::terminal_ipc::capabilities::Capability;
        match crate::device::selected() {
            Some(device)
                if authority.token().is_some() && !self.supports(Capability::LinkedPrompts) =>
            {
                Err(ControlError::DeviceAccess(format!(
                    "{0} runs an earlier version of cagents, which would show this prompt as the person's own, so it was not sent. Send it with `cagents send`, or have cagents updated there with `cagents device update {0}`",
                    device.name
                )))
            }
            _ => Ok(()),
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
        if let ClientRequest::Agent {
            authority,
            operation,
        } = &request
            && operation.follows_up()
        {
            self.check_follow_up(authority)?;
        }
        // Refused here too: a device from before it refused these takes them.
        if let ClientRequest::Command {
            authority,
            operation: crate::commands::Request::Run(run),
        } = &request
            && run.agent.is_some()
            && authority.token().is_some()
            && crate::device::selected().is_some()
        {
            return Err(ControlError::DeviceAccess(
                crate::commands::NOT_ON_A_DEVICES_AGENT.into(),
            ));
        }
        // A proof's own requests are part of renewal.
        if !matches!(
            request,
            ClientRequest::PeerChallenge
                | ClientRequest::PeerAuthenticate { .. }
                | ClientRequest::SignDeviceChallenge { .. }
        ) {
            self.renew_device_peer(sign, deadline)?;
        }
        let session = match &request {
            ClientRequest::Agent { authority, .. }
            | ClientRequest::Automation { authority, .. }
            | ClientRequest::Command { authority, .. }
            | ClientRequest::Candidates { authority, .. }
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
            ClientRequest::Candidates { request, .. } => ClientRequest::Candidates {
                authority: peer,
                request,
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
        // The proof is this connection's and a step of another request, which
        // is what is asked again and what a caller counts.
        let (redial, written) = (self.redial.take(), self.requests_written);
        // Renewal can run on a streaming connection. The response reader
        // absorbs events for every terminal already in terminal_streams.
        let reply = match deadline {
            Some(deadline) => {
                self.request_until(request, None, RequestDeadline::DeviceProof(deadline))
            }
            None => self.request_strict(request),
        };
        self.redial = redial;
        self.requests_written = written;
        reply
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
        // This computer may have linked the name to another one while this
        // connection stood. Checked once signed, since a link is made only
        // after its device is saved, so no later link's proof goes out here.
        crate::device::verify_selected()
            .map_err(|error| ControlError::DeviceAccess(error.to_string()))?;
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

    /// Waits for mail, or for a change to the device's sessions, on a
    /// connection [`Self::prove_relay`] proved; `None` from a device whose
    /// daemon predates listing its sessions, which is sent nothing.
    #[cfg(feature = "host")]
    pub fn relay_watch(
        &mut self,
        request: crate::device_trust::RelayWatch,
        deadline: Instant,
    ) -> Result<Option<crate::device_trust::RelayNews>, ControlError> {
        use crate::device_trust::{Sessions, SessionsReply, SessionsV2};
        use crate::terminal::ipc::named::Operation as _;
        let request = Sessions::Watch(request);
        let reply = if self.supports(SessionsV2::CAPABILITY) {
            self.request_named_until(SessionsV2(request), deadline)?
                .map(|reply| reply.into_reply(crate::chat::now_ms().unwrap_or_default()))
        } else {
            self.request_named_until(request, deadline)?
        };
        match reply {
            Some(SessionsReply::News(news)) => Ok(Some(news)),
            Some(SessionsReply::Elsewhere(_)) => Err(ControlError::UnexpectedMessage {
                expected: "a device's mail and sessions",
                actual: "the sessions on its own devices",
            }),
            None => Ok(None),
        }
    }

    /// Asks a device about the prompts waiting there: a person whom to let
    /// answer them, a connection [`Self::prove_relay`] proved the rest. `None`
    /// from a device whose daemon predates it.
    pub fn device_prompts(
        &mut self,
        request: crate::automations::prompts::remote::Request,
        deadline: Instant,
    ) -> Result<Option<crate::automations::prompts::remote::Reply>, ControlError> {
        let request = crate::terminal_ipc::named::DevicePrompts(request);
        let reply = self.request_named_until(request, deadline)?;
        Ok(reply.map(|crate::terminal_ipc::named::DevicePromptsReply(reply)| reply))
    }

    /// Reads or stops the linked computers that answer the prompts here; `None`
    /// from a daemon that predates it.
    pub fn device_answerers(
        &mut self,
        request: crate::automations::prompts::remote::Answering,
    ) -> Result<Option<Vec<crate::automations::prompts::remote::Answerer>>, ControlError> {
        let request = crate::terminal_ipc::named::DeviceAnswerers(request);
        let deadline = Instant::now() + ANSWERERS_TIMEOUT;
        let reply = self.request_named_until(request, deadline)?;
        Ok(reply.map(|crate::terminal_ipc::named::DeviceAnswerersReply(reply)| reply))
    }

    /// Reads or chooses the linked devices whose prompts an automation here
    /// answers; `None` from a daemon that predates it.
    pub fn prompt_devices(
        &mut self,
        request: crate::automations::prompts::devices::Request,
    ) -> Result<Option<crate::automations::prompts::devices::Reply>, ControlError> {
        let request = crate::terminal_ipc::named::PromptDevices(request);
        let reply = self.request_named(request)?;
        Ok(reply.map(|crate::terminal_ipc::named::PromptDevicesReply(reply)| reply))
    }

    /// Reads this daemon's current mail-relay state for each linked device
    /// whose agents are allowed, or `None` when the daemon predates the query.
    pub fn device_relay_statuses(
        &mut self,
    ) -> Result<Option<Vec<crate::device_trust::DeviceRelayStatus>>, ControlError> {
        self.request_named(crate::device_trust::RelayStatuses)
    }

    /// Reads this daemon's current mail-relay state, failing if the daemon does
    /// not answer before `deadline`.
    pub fn device_relay_statuses_before(
        &mut self,
        deadline: Instant,
    ) -> Result<Option<Vec<crate::device_trust::DeviceRelayStatus>>, ControlError> {
        self.request_named_until(crate::device_trust::RelayStatuses, deadline)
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
        let patience = device_operation_patience(&operation);
        self.device_operation_by(
            operation,
            RequestDeadline::Request(Instant::now() + patience),
        )
    }

    /// [`Self::device_operation`] answered by `deadline`, or failed with a
    /// timeout.
    #[cfg(feature = "ui")]
    pub fn device_operation_until(
        &mut self,
        operation: crate::device_service::Operation,
        deadline: Instant,
    ) -> Result<crate::device_service::Reply, ControlError> {
        self.device_operation_by(operation, RequestDeadline::Request(deadline))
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

    /// Preflights or removes a device worktree bound to the inspected checkout
    /// and Git registration. `None` means the daemon predates this operation.
    pub fn device_worktree_removal(
        &mut self,
        request: crate::device_service::worktree_removal::Request,
    ) -> Result<Option<crate::device_service::worktree_removal::Reply>, ControlError> {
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
        mut request: crate::terminal_ipc::named::ArtifactShow,
    ) -> Result<Option<crate::artifact::Shown>, ControlError> {
        request.authority = self.device_authority(request.authority)?;
        self.request_named(request)
    }

    /// What a new chat at `place` offers before it starts, or `None`
    /// from a daemon that predates the question.
    pub fn draft_commands(
        &mut self,
        place: crate::chat::draft_commands::Place,
    ) -> Result<Option<crate::chat::draft_commands::Offered>, ControlError> {
        self.request_named_until(
            crate::chat::draft_commands::Request(place),
            Instant::now() + DEVICE_OPERATION_DEADLINE,
        )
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

    /// Where the computer that runs `terminal` keeps its output, or `None` from
    /// a service too old to say.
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
        let end = deadline.and_then(RequestDeadline::end);
        self.ask(request, end, |client, request| {
            client.request_on_connection(request, streaming_terminal, deadline)
        })
    }

    fn request_on_connection(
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
            Some(
                RequestDeadline::Request(deadline) | RequestDeadline::TerminalAttachment(deadline),
            ) => Some(deadline),
            _ => inventory_deadline.or(window_deadline).or(device_deadline),
        };
        let request = self
            .for_device_with(request, sign_here, proof_deadline)
            .map_err(|error| {
                if let Some(expired) = timeout() {
                    return expired;
                }
                if is_timeout_error(&error) {
                    #[cfg(feature = "ui")]
                    if device_deadline.is_some() {
                        return ControlError::DeviceReadTimeout;
                    }
                    if inventory_deadline.is_some() {
                        return ControlError::TerminalListTimeout;
                    }
                    if window_deadline.is_some() {
                        return ControlError::WindowObservationTimeout;
                    }
                }
                error
            })?;
        let await_approval = matches!(deadline, Some(RequestDeadline::AwaitApproval));
        #[cfg(feature = "ui")]
        let device_proof = matches!(deadline, Some(RequestDeadline::DeviceProof(_)));
        let (deadline, list_limited) = match deadline {
            None | Some(RequestDeadline::AwaitApproval) => (None, false),
            Some(
                RequestDeadline::Request(deadline)
                | RequestDeadline::TerminalAttachment(deadline)
                | RequestDeadline::WindowObservation(deadline)
                | RequestDeadline::DeviceProof(deadline),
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
            .request_inner_unobserved(request, streaming_terminal, deadline, await_approval)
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
        if !matches!(result, Err(ControlError::DeviceReadTimeout))
            && !(device_proof && result.as_ref().is_err_and(is_timeout_error))
            && !self
                .given_up
                .as_ref()
                .is_some_and(crate::process::CancellationToken::is_cancelled)
        {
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
        await_approval: bool,
    ) -> Result<ServerResponse, ControlError> {
        let reply_timeout = if await_approval {
            None
        } else {
            Some(
                deadline
                    .map(|end| end.saturating_duration_since(Instant::now()))
                    .unwrap_or(io_timeout()),
            )
        };
        let request_id = self.take_request_id();
        let envelope = ClientEnvelope {
            version: self.protocol,
            request_id,
            proof: Some(self.run.proof.clone()),
            request,
        };
        if let Some(deadline) = deadline {
            // Only the holder's acknowledgement can need the longer spawn
            // budget. Sending its request must still use normal I/O.
            let write_deadline = if matches!(
                envelope.request,
                ClientRequest::Spawn { .. } | ClientRequest::CompletePendingTerminal { .. }
            ) {
                deadline.min(Instant::now() + io_timeout())
            } else {
                deadline
            };
            write_frame_for(
                self.protocol,
                &mut DeadlineWriter::new(&mut self.stream, write_deadline),
                &envelope,
            )?;
        } else if await_approval {
            write_frame_for(
                self.protocol,
                &mut DeadlineWriter::new(&mut self.stream, Instant::now() + io_timeout()),
                &envelope,
            )?;
            self.stream
                .set_read_timeout(None)
                .map_err(ControlError::Configure)?;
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
            let (envelope, frame_bytes) = self.read_requested_envelope(deadline, reply_timeout)?;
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
            // It may still finish the request: see `is_turned_away`.
            Some(ServerMessage::HostShuttingDown) => Err(ControlError::ConnectionClosed),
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
            ServerMessage::CandidatesChanged => {
                let update = crate::notifications::Update::CandidatesChanged;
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
        if *proof != self.run.proof {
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
) -> Result<(), ControlError> {
    crate::terminal_ipc::encoding_for(protocol, || write_frame(writer, value))
        .map_err(|error| unwritten(protocol, error))
}

/// Why a request to a daemon of `protocol` was not written. An older daemon
/// has no encoding for what was added since, such as a provider. Refusing that
/// is the daemon's to do, and as final as its own refusal: the same request
/// fails on every connection to it, so whoever holds one for a retry must drop
/// it.
fn unwritten(protocol: u16, error: FrameError) -> ControlError {
    if protocol < PROTOCOL_VERSION && matches!(error, FrameError::InvalidPayload(_)) {
        return ControlError::Remote {
            code: ProtocolErrorCode::InvalidRequest,
            message: "The background service runs an older cagents that doesn't support this. \
                      Update it, then try again."
                .into(),
            retryable: false,
        };
    }
    error.into()
}

/// Reads a daemon's message as a daemon of `protocol` encoded it, which is
/// older than this one when it is an update source.
fn read_server_frame_from(
    protocol: u16,
    reader: &mut impl std::io::Read,
) -> Result<Option<ServerEnvelope>, FrameError> {
    use crate::terminal_ipc::{decoding_from, named};

    let frame = decoding_from(protocol, || named::read_response(reader))?;
    let mut envelope = frame.map(named::Frame::baseline).transpose()?;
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

/// What a request that got no reply within `timeout` reports, in the words the
/// window's notice about the background service uses too.
pub fn unanswered(timeout: Duration) -> String {
    format!(
        "the background service did not answer within {}",
        reply_budget(timeout)
    )
}

/// Whether `message` tells of a request that got no reply, as [`unanswered`]
/// does. A device, a daemon or an update of an older version says it of "the
/// daemon". Either may begin a sentence.
pub fn says_unanswered(message: &str) -> bool {
    let message = message.to_ascii_lowercase();
    [
        "the background service did not answer within",
        "the daemon did not answer within",
    ]
    .iter()
    .any(|unanswered| message.contains(unanswered))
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
    match error {
        ControlError::NotSent(inner) => is_timeout_error(inner),
        ControlError::ReplyTimeout { .. }
        | ControlError::WaitTimeout { .. }
        | ControlError::SnapshotTimeout { .. }
        | ControlError::TerminalListTimeout => true,
        ControlError::Frame(FrameError::Io(error)) => matches!(
            error.kind(),
            io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
        ),
        _ => false,
    }
}

/// Whether `attached` is the chat that was `asked` for. Its service can know
/// what the conversation is called where the request didn't.
fn is_asked_chat(attached: &crate::chat::Session, asked: &crate::chat::Session) -> bool {
    if asked.launch.session_id.is_some() {
        return attached == asked;
    }
    let mut unnamed = attached.clone();
    unnamed.launch.session_id = None;
    &unnamed == asked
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
        | ServerMessage::CandidatesChanged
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
        ServerMessage::CandidatesChanged => "candidates_changed",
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
        ServerResponse::FileOpened(_) => "file_opened",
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
pub const STOP_REFUSED_BUSY: &str = "The background service was busy finishing another operation, so nothing was stopped. Try again in a moment.";

/// `count` of the chats and terminals a background service runs, together.
pub fn chats_and_terminals(count: u64) -> String {
    match count {
        1 => "1 chat or terminal".to_owned(),
        count => format!("{count} chats and terminals"),
    }
}

/// One plain line about a shutdown outcome, for the tray menu and the stop
/// confirmation, which have room for a sentence rather than the CLI's full
/// account of what was and was not requested.
pub fn shutdown_outcome_summary(outcome: &ShutdownOutcome) -> String {
    match *outcome {
        ShutdownOutcome::Accepted {
            live_terminals_before: 0,
            ..
        } => "Stopping the background service…".into(),
        ShutdownOutcome::Accepted {
            live_terminals_before,
            ..
        } => format!(
            "Stopping… {} will close",
            chats_and_terminals(live_terminals_before)
        ),
        ShutdownOutcome::EmptyRequired { current_count }
        | ShutdownOutcome::ConfirmationRequired { current_count } => {
            format!(
                "Stop needs confirmation: {} open",
                chats_and_terminals(current_count)
            )
        }
        ShutdownOutcome::InventoryChanged { current_count } => format!(
            "Not stopped: chats, terminals or background tasks changed ({} open now). Refresh and try again.",
            chats_and_terminals(current_count)
        ),
        ShutdownOutcome::Expired => "Not stopped: the confirmation expired. Try again.".into(),
        ShutdownOutcome::DaemonRestarted => {
            "Not stopped: the background service restarted. Try again.".into()
        }
        ShutdownOutcome::InvalidCapability => {
            "Not stopped: the confirmation was not accepted. Try again.".into()
        }
        ShutdownOutcome::AlreadyShuttingDown => {
            "The background service is already stopping…".into()
        }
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
        .args(cagents_repository::git_read::locating(directory))
        .args(["rev-parse", "--path-format=absolute", "--git-common-dir"])
        .current_dir(directory)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| {
            if error.kind() == io::ErrorKind::NotFound {
                crate::git_requirement::missing().to_owned()
            } else {
                format!("could not run git: {error}")
            }
        })?;
    if !output.status.success()
        && crate::git_requirement::is_macos_stand_in(&String::from_utf8_lossy(&output.stderr))
    {
        return Err(crate::git_requirement::missing().to_owned());
    }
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
mod tests;
