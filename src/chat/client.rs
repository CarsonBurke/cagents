//! Native chat connection to the same authenticated daemon as hosted terminals.
use super::{Command, Intent, Session, Snapshot, StartFailure};
use crate::{
    account::LiveReport,
    agent::{ActivityState, background::Background},
    device::DeviceEndpoint,
    model::{DaemonRun, DaemonTurn, HostSessionProof, TerminalId},
    terminal_ipc::{
        self as ipc, ClientEnvelope, ClientRequest, FrameCodec, PROTOCOL_VERSION, ServerEnvelope,
        ServerMessage, ServerResponse,
        capabilities::Capabilities,
        client_session::{
            DeadlineReader, DeadlineWriter, Greeting, ReplyError, connect_until, validate_reply,
        },
        named::Operation as _,
    },
};
use arc_swap::ArcSwap;
use std::{
    cell::Cell,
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
mod handshake;
mod places;
mod publication;
mod retirement;

use handshake::*;
pub use handshake::{Cancelled, SwitchCancel, is_parked_codex_retry_source, says_not_reopened};
pub use places::Place;
use places::Places;
use publication::*;
pub use publication::{SourceClock, UpgradeRecovery};
use retirement::*;
/// How long the agent's process may miss transcript reads before the reader
/// shows that it is not responding.
const UNANSWERED_GRACE: Duration = Duration::from_secs(15);
/// Longer than the daemon gives a provider to open a saved conversation, so
/// the reply says what happened; see `OPENING_SAVED` in the daemon's `chat`.
const CHAT_ATTACH_TIMEOUT: Duration = Duration::from_secs(70);
const CHAT_IO_TIMEOUT: Duration = Duration::from_secs(5);
// The daemon answers an account switch before its client stops listening.
const _: () = assert!(super::ACCOUNT_SWITCH_LIMIT.as_secs() + 15 <= CHAT_ATTACH_TIMEOUT.as_secs());
/// How long to look for a conversation whose move went unanswered, at least.
const LOST_MOVE: Duration = Duration::from_secs(10);
/// How often to look for it.
const LOST_MOVE_LOOK: Duration = Duration::from_secs(1);
/// How soon the search ends once the person takes the send back.
const LOST_MOVE_CANCEL: Duration = Duration::from_millis(100);
/// How often one send asks for its account switch while what the conversation
/// shows keeps going out of date.
const SWITCH_ASKS: usize = 4;
/// How long a refused switch waits for the newer state it was refused for.
const SWITCH_NEWER_STATE: Duration = Duration::from_secs(2);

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
    } else if intent == Intent::Restore && !endpoint.is_remote() {
        // A window restores its chats by itself, so they share one start of the
        // daemon, and each has to know when none has answered for it yet. A
        // device's chats it only ever joins, whatever the failure was.
        crate::terminal::connect_ready_daemon_for_restore_at(endpoint)
            .map(ChatStream::from)
            .map_err(|error| restore_unasked(&error))
    } else {
        crate::terminal::connect_ready_daemon_for_explicit_action_at(endpoint)
            .map(ChatStream::from)
            .map_err(|error| error.to_string().into())
    }
}

/// A restore that no daemon was asked for: none runs or can be started, it is
/// being updated, or its handshake failed. The restore is still owed.
fn restore_unasked(error: &crate::terminal::HostedTerminalStartError) -> StartFailure {
    use crate::{control::ControlError, terminal::HostedTerminalStartError};
    let recovery = match error {
        HostedTerminalStartError::HostProtocol(ControlError::ReplyTimeout { .. })
        | HostedTerminalStartError::Connect(ControlError::ReplyTimeout { .. }) => {
            super::Recovery::Unresponsive
        }
        _ => super::Recovery::Unreached,
    };
    StartFailure {
        message: error.to_string(),
        recovery,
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
        protocol: u16,
        run: DaemonRun,
        capabilities: Capabilities,
    },
    Bare(UnixStream),
}

/// A conversation that `source` names, to go on under another account.
struct AccountMove<'a> {
    source: Session,
    /// The generation an automatic switch goes by, and what takes it back.
    automatic: Option<(u64, SwitchCancel)>,
    /// When the daemon was asked, while its answer isn't known.
    asked: &'a Cell<Option<Instant>>,
}

impl From<UnixStream> for ChatStream {
    fn from(stream: UnixStream) -> Self {
        Self::Bare(stream)
    }
}

impl From<crate::control::ControlClient> for ChatStream {
    fn from(client: crate::control::ControlClient) -> Self {
        let protocol = client.protocol();
        let capabilities = client.capabilities();
        let (stream, run) = client.into_handshaken_stream();
        Self::Proven {
            stream,
            protocol,
            run,
            capabilities,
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

/// Why a conversation didn't come back from its move to another account.
#[derive(Debug)]
struct MoveFailure {
    failure: StartFailure,
    /// The daemon was asked and never answered, and the conversation wasn't
    /// found on its new account.
    unanswered: bool,
}

impl MoveFailure {
    /// For a switch a send asked for. One that went unanswered proves neither
    /// that the original closed nor that its account is gone, so the window
    /// goes by what the original shows.
    fn of_switch(self) -> StartFailure {
        if self.unanswered {
            StartFailure {
                recovery: super::Recovery::Unresponsive,
                ..self.failure
            }
        } else {
            self.failure
        }
    }
}

/// What one look for a moved conversation attached, and whether the window has
/// been given it.
type Look = Result<(ClientHandle, Arc<AtomicBool>), StartFailure>;

/// Looks until `until`, or until `cancelled`, for the conversation `source`
/// named, which `attach` attaches where it went on. The daemon hosts its new
/// process before that has opened the conversation, and closes one that
/// doesn't. Such a process already shows the ID it was launched with, so only
/// being ready says that it has.
///
/// One look can wait for a daemon that hangs far longer than this may, so each
/// has a thread of its own. The last one is left to end by itself, and what it
/// attaches is dropped with it.
fn find_moved(
    source: &Session,
    until: Instant,
    pause: Duration,
    cancelled: impl Fn() -> bool,
    attach: impl Fn() -> Look + Send + Sync + 'static,
) -> Option<ClientHandle> {
    use crossbeam_channel::RecvTimeoutError;

    let attach = Arc::new(attach);
    loop {
        let (attached, look) = crossbeam_channel::bounded(1);
        let attach = Arc::clone(&attach);
        let started = thread::Builder::new()
            .name("cagents-moved-chat".into())
            .spawn(move || {
                let _ = attached.send(attach());
            });
        if let Err(error) = started {
            tracing::debug!(%error, "could not look for a conversation on its new account");
        }
        let found = loop {
            if cancelled() {
                return None;
            }
            let left = until.saturating_duration_since(Instant::now());
            match look.recv_timeout(left.min(LOST_MOVE_CANCEL)) {
                Ok(found) => break Some(found),
                // It never started, or panicked.
                Err(RecvTimeoutError::Disconnected) => break None,
                Err(RecvTimeoutError::Timeout) if left.is_zero() => return None,
                Err(RecvTimeoutError::Timeout) => {}
            }
        };
        match found {
            Some(Ok((handle, given))) => {
                let shown = handle.snapshot();
                if shown.ready
                    && !shown.exited
                    && shown.session_id == source.launch.session_id
                    && super::is_account_recovery(source, &handle.session())
                {
                    given.store(true, Ordering::Release);
                    return Some(handle);
                }
            }
            Some(Err(failure)) => {
                tracing::debug!(reason = %failure.message, "the conversation isn't on its new account yet");
            }
            None => {}
        }
        let next = Instant::now() + pause;
        if next >= until {
            return None;
        }
        while Instant::now() < next {
            if cancelled() {
                return None;
            }
            let left = next.saturating_duration_since(Instant::now());
            thread::sleep(left.min(LOST_MOVE_CANCEL));
        }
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
            RetryAdvice::RecheckOwner => Recovery::RecheckOwner,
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
    crate::control::unanswered(timeout)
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
    /// A hidden read kept more bytes. Recheck the window's memory budget
    /// without refreshing the presentation or recording activity.
    HiddenBodyGrew,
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
    /// Searches asked for between the chat being shown here and the daemon
    /// being told of it. They go out right behind the visible frame, or end
    /// with the hidden one when the chat was hidden again before that.
    waiting_finds: Vec<WaitingFind>,
}
impl Wire {
    /// Writes one frame. An I/O error can leave part of it sent, which the
    /// daemon would complete with the next frame's bytes, so the connection
    /// ends there. Any other error comes before the first byte.
    fn write_frame(&mut self, frame: &impl serde::Serialize) -> Result<(), ipc::FrameError> {
        let written = self.codec.write(&mut self.stream, frame);
        if matches!(written, Err(ipc::FrameError::Io(_))) {
            let _ = self.stream.shutdown(Shutdown::Both);
        }
        written
    }
}
struct WaitingFind {
    frame: ipc::named::NamedEnvelope,
    reply: FindReply,
}
struct PendingCommand {
    prompt: bool,
    /// Whether, once written, this request's outcome is unknown until the
    /// daemon answers, rather than failed: a message, which the conversation
    /// may have all the same.
    uncertain: bool,
    reply: crossbeam_channel::Sender<Result<Answer, CommandFailure>>,
}

/// How long the daemon has to answer a request.
const REPLY_WAIT: Duration = Duration::from_secs(40);
/// How long it has to start a conversation from before a message: a little
/// longer than it waits for the agent itself.
const BRANCH_WAIT: Duration = Duration::from_secs(85);

/// What the daemon answered a request it carried out.
#[derive(Debug, Clone, PartialEq)]
enum Answer {
    Done,
    /// The conversation goes on in this terminal.
    Terminal(Box<crate::model::TerminalSession>),
    /// The turn a Stop was for had ended, and the next one runs on.
    StopCameLate,
    /// Whether one task left running can be stopped here.
    StopsTasks(bool),
    /// How stopping one went.
    Task(super::TaskStop),
    /// Whether a provider that stopped by itself can start again here.
    ResumesAfterStop(bool),
    /// Whether a conversation from before a message can be started here.
    BranchesBefore(bool),
    /// How starting one went.
    Branched(super::BranchedBefore),
}

impl From<Option<crate::model::TerminalSession>> for Answer {
    fn from(terminal: Option<crate::model::TerminalSession>) -> Self {
        terminal.map_or(Self::Done, |terminal| Self::Terminal(Box::new(terminal)))
    }
}

impl PendingCommand {
    fn disconnected(self, detail: &str, fate: Fate) {
        let failure = CommandFailure::unanswered(detail, self.uncertain, fate);
        let _ = self.reply.try_send(Err(failure));
    }
}

/// Why a command didn't end in "done".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandFailure {
    /// What there is to say of it, unless the command is sent again.
    pub failure: StartFailure,
    pub fate: Fate,
}

/// What became of a command that didn't end in "done", which decides whether it
/// may be sent again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fate {
    /// The failure says it: the daemon refused the command, or ended the chat,
    /// or it goes on and just hasn't answered. Nothing more is to come of it.
    Settled,
    /// Nobody did anything with it: it never arrived whole, or the daemon said
    /// that it leaves without having answered it, or turned it away for being
    /// about to leave or not ready yet. Sent again, it is carried out once.
    NotTaken,
    /// The connection ended without a word on it. It may have been carried out.
    Unknown,
}

impl CommandFailure {
    /// A command without an answer, for the reason `detail` gives. For an
    /// `uncertain` one that is the lesser news: the conversation may have it.
    fn unanswered(detail: &str, uncertain: bool, fate: Fate) -> Self {
        let message = if uncertain {
            super::failure::delivery::LOST_DELIVERY_OUTCOME
        } else {
            detail
        };
        Self {
            failure: message.into(),
            fate,
        }
    }
}

impl From<ipc::ProtocolError> for CommandFailure {
    fn from(error: ipc::ProtocolError) -> Self {
        use super::failure::{SETTINGS_ON_THE_WAY, delivery};

        let turned_away = error.is_turned_away()
            // The conversation's own process, which outlives daemons, is on
            // its way from one to the next.
            || [
                delivery::HANDOVER_INPUT,
                delivery::RECONNECTING_INPUT,
                SETTINGS_ON_THE_WAY,
            ]
            .contains(&error.message.as_str());
        Self {
            failure: start_failure(error),
            fate: if turned_away {
                Fate::NotTaken
            } else {
                Fate::Settled
            },
        }
    }
}

impl From<String> for CommandFailure {
    fn from(message: String) -> Self {
        Self {
            failure: message.into(),
            fate: Fate::Settled,
        }
    }
}

impl From<&str> for CommandFailure {
    fn from(message: &str) -> Self {
        message.to_owned().into()
    }
}

const FIND_DISCONNECTED: &str = "Chat is disconnected; its earlier messages can't be searched";

/// A search on the wire, or waiting to go out on it. Dropping it forgets the
/// answer, and takes back a search that is still waiting.
struct AskedFind<'a> {
    pending: &'a FindPending,
    /// Where it waits, when it wasn't sent at once.
    waits_on: Option<&'a Mutex<Wire>>,
    id: u64,
    answer: crossbeam_channel::Receiver<Result<Option<super::find::Found>, String>>,
}

impl AskedFind<'_> {
    fn wait(self, timeout: Duration) -> Result<Option<super::find::Found>, String> {
        self.answer
            .recv_timeout(timeout)
            .map_err(|_| "The search timed out".to_string())?
    }
}

impl Drop for AskedFind<'_> {
    fn drop(&mut self) {
        self.pending
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&self.id);
        if let Some(wire) = self.waits_on {
            wire.lock()
                .unwrap_or_else(|p| p.into_inner())
                .waiting_finds
                .retain(|find| find.frame.request_id != self.id);
        }
    }
}

type Pending = Arc<Mutex<BTreeMap<u64, PendingCommand>>>;
type FilePending =
    Arc<Mutex<BTreeMap<u64, crossbeam_channel::Sender<Result<super::FileChangeReply, String>>>>>;
type FindReply = crossbeam_channel::Sender<Result<Option<super::find::Found>, String>>;
type FindPending = Arc<Mutex<BTreeMap<u64, FindReply>>>;
type TextCopyPending =
    Arc<Mutex<BTreeMap<u64, crossbeam_channel::Sender<Result<super::TextCopyPage, String>>>>>;
const TEXT_COPY_TIMEOUT: Duration = Duration::from_secs(40);
const FIND_TIMEOUT: Duration = Duration::from_secs(40);

struct TextCopyReservation<'a>(&'a AtomicUsize);

impl Drop for TextCopyReservation<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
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
    turn: Option<DaemonTurn>,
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
    places: Arc<Places>,
    alive: Arc<AtomicBool>,
    /// Set before `alive` is cleared, where the daemon said that it leaves.
    left: Arc<AtomicBool>,
    visible: Arc<AtomicBool>,
    reads: Arc<Reads>,
    wake: Arc<dyn Fn(Wake) + Send + Sync>,
    reader: Mutex<Option<JoinHandle<()>>>,
    pending: Pending,
    file_pending: FilePending,
    find_pending: FindPending,
    /// Whether the daemon finds text in a conversation.
    can_find: bool,
    /// Whether the daemon takes a Stop that says what was on screen.
    can_stop_seen: bool,
    /// Whether the daemon can be asked to stop one task left running.
    can_stop_tasks: bool,
    /// Whether the daemon says if a provider that stopped by itself can start
    /// again in its chat.
    can_tell_resumes: bool,
    /// Whether the daemon can be asked for a conversation from before one of
    /// the reader's messages.
    can_branch_before: bool,
    asked_branches_before: AtomicBool,
    /// Whether it can for this chat's agent, once it has said.
    branches_before: std::sync::OnceLock<bool>,
    asked_stops_tasks: AtomicBool,
    /// Whether it can for this chat's agent, once it has said.
    stops_tasks: std::sync::OnceLock<bool>,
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
    /// Whether the person wrote to the chat since the worker last looked, so
    /// the daemon hears of a message held behind an earlier one too.
    wrote: AtomicBool,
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
        self.observe_current()
    }

    fn observe_current(&mut self) -> bool {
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
    background: Option<Background>,
    pending: bool,
}

impl ActivityObservation {
    fn observe(
        &mut self,
        generation: u64,
        state: ActivityState,
        background: Option<Background>,
    ) -> bool {
        if generation < self.generation {
            return false;
        }
        self.generation = generation;
        if self.state == state && self.background == background {
            return false;
        }
        self.state = state;
        self.background = background;
        !std::mem::replace(&mut self.pending, true)
    }

    fn take(&mut self) -> (ActivityState, Option<Background>) {
        self.pending = false;
        (self.state, self.background.clone())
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
/// The connection's presentation reads. At most one is on the wire, sent by
/// the reader when the daemon announces a change, or by the visibility worker
/// right behind the frame that shows the chat, which spares that announcement's
/// round trip.
struct Reads {
    publication: Arc<Publications>,
    body_requested: Arc<AtomicBool>,
    can_read_lean: bool,
    /// Taken after the wire's lock, and never held across socket IO.
    state: Mutex<ReadState>,
}
#[derive(Default)]
struct ReadState {
    /// The read awaiting its reply.
    pending: Option<SentRead>,
    /// Whether something may have changed that no sent read covers.
    due: bool,
    /// Whether the next read asks for everything, because what is held is not
    /// a base the daemon's changes can follow.
    resync: bool,
    ahead: Ahead,
    /// Whether the chat was hidden since the last answer taken in sight.
    behind: bool,
    /// Digests of static sections currently held by the publication, for
    /// section-versioned lean deltas.
    sections: super::lean::SectionDigests,
    /// The subagent currently viewed in the UI, if any.
    focused_subagent: Option<String>,
}
/// One read made while the chat is hidden, for when it is shown. The daemon
/// is told the chat is visible for just that long, as it answers no other
/// subscriber.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Ahead {
    #[default]
    No,
    /// No sent read began after it was asked for.
    Asked,
    Sent,
}
impl ReadState {
    fn sendable(&self) -> bool {
        self.due && self.pending.is_none()
    }
}
impl Reads {
    fn new(
        publication: Arc<Publications>,
        body_requested: Arc<AtomicBool>,
        can_read_lean: bool,
        sections: super::lean::SectionDigests,
    ) -> Self {
        Self {
            publication,
            body_requested,
            can_read_lean,
            state: Mutex::new(ReadState {
                sections,
                ..ReadState::default()
            }),
        }
    }
    fn set_sections(&self, sections: super::lean::SectionDigests) {
        self.state().sections = sections;
    }
    fn sections(&self) -> super::lean::SectionDigests {
        self.state().sections
    }
    fn focused_subagent(&self) -> Option<String> {
        self.state().focused_subagent.clone()
    }
    fn set_focused_subagent(&self, subagent: Option<String>) {
        self.state().focused_subagent = subagent;
    }
    fn state(&self) -> std::sync::MutexGuard<'_, ReadState> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }
    fn mark_due(&self) {
        self.state().due = true;
    }
    /// The held body cannot be followed; ask for the whole window next.
    fn resync(&self) {
        let mut state = self.state();
        state.resync = true;
        state.due = true;
    }
    fn pending(&self) -> Option<SentRead> {
        self.state().pending
    }
    /// The pending read's reply has been dealt with. Until then no other read
    /// goes out, as it would follow a base the reply is about to replace.
    /// Returns whether that ends a read ahead: one whose reply could not be
    /// used is made again, but one that `failed` is left to the read that
    /// showing the chat makes, as nothing would pace another try.
    fn answered(&self, failed: bool) -> bool {
        let mut state = self.state();
        state.pending = None;
        let ended = state.ahead == Ahead::Sent && (failed || !state.resync);
        if ended {
            state.ahead = Ahead::No;
        }
        ended
    }
    fn fall_behind(&self) {
        self.state().behind = true;
    }
    /// An answer arrived for a chat that is `visible`: what is held is what
    /// there is, unless the answer could not be used. Returns whether it may
    /// not have been until now.
    fn catch_up(&self, visible: &AtomicBool) -> bool {
        let mut state = self.state();
        visible.load(Ordering::Acquire) && !state.resync && std::mem::take(&mut state.behind)
    }
    /// Whether the chat fell behind and no read is to tell what it missed.
    fn left_behind(&self) -> bool {
        let state = self.state();
        state.behind && !state.due && state.pending.is_none()
    }
    /// Ask for one read of a hidden chat.
    fn ask_ahead(&self) {
        let mut state = self.state();
        state.ahead = Ahead::Asked;
        state.due = true;
    }
    fn cancel_ahead(&self) {
        self.state().ahead = Ahead::No;
    }
    fn reads_ahead(&self) -> bool {
        self.state().ahead != Ahead::No
    }
    /// Send the read that is due, unless one is already on the wire or the
    /// daemon was last told the chat is hidden. It then stays due: the reply,
    /// or the visible frame still to come, sends it.
    fn send_due(
        &self,
        wire: &Mutex<Wire>,
        proof: &HostSessionProof,
        next: &AtomicU64,
        chat_id: TerminalId,
    ) -> Result<(), String> {
        // Asked after every frame, so the wire, which a long prompt can hold,
        // is waited for only when there is something to send.
        if !self.state().sendable() {
            return Ok(());
        }
        let mut wire = wire.lock().unwrap_or_else(|p| p.into_inner());
        if !wire.announced {
            return Ok(());
        }
        let (id, after_generation, lean_ask) = {
            let mut state = self.state();
            if !state.sendable() {
                return Ok(());
            }
            let id = next.fetch_add(1, Ordering::Relaxed);
            state.due = false;
            if state.ahead == Ahead::Asked {
                state.ahead = Ahead::Sent;
            }
            state.pending = Some(SentRead {
                id,
                hidings: wire.hidings,
            });
            let held = self.publication.current.load();
            let follows =
                !state.resync && (held.resident || !self.body_requested.load(Ordering::Acquire));
            let after_generation = follows.then_some(held.snapshot.generation);
            let lean_ask = self.can_read_lean.then(|| {
                let focused_subagent = state.focused_subagent.clone();
                let has_focused_items = focused_subagent.as_deref().is_some_and(|subagent_id| {
                    held.snapshot
                        .subagents
                        .iter()
                        .any(|agent| agent.id == subagent_id && !agent.items.is_empty())
                });
                super::lean::ReadAsk {
                    chat_id,
                    after_generation,
                    sections: if after_generation.is_some() {
                        state.sections
                    } else {
                        super::lean::SectionDigests::default()
                    },
                    focused_subagent,
                    has_focused_items,
                }
            });
            (id, after_generation, lean_ask)
        };
        if let Some(ask) = lean_ask {
            let frame = ipc::named::NamedEnvelope::new(
                wire.codec.protocol(),
                id,
                proof.clone(),
                ipc::named::ChatReadLean::CAPABILITY,
                ipc::named::ChatReadLean(ask),
            )
            .map_err(|error| error.to_string())?;
            return wire
                .write_frame(&frame.wire())
                .map_err(|error| error.to_string());
        }
        write_request(
            &mut wire,
            proof,
            id,
            ClientRequest::ChatRead {
                chat_id,
                after_generation,
            },
        )
    }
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
    wire.write_frame(&ClientEnvelope {
        version: wire.codec.protocol(),
        request_id: id,
        proof: Some(proof.clone()),
        request,
    })
    .map_err(|error| match error {
        // Found before any of it was written.
        ipc::FrameError::InvalidLength { .. } | ipc::FrameError::Allocation { .. } => {
            super::failure::delivery::OVERSIZED_INPUT.into()
        }
        error => error.to_string(),
    })?;
    if let Some(visible) = visibility {
        wire.announced = visible;
        let waiting_finds = std::mem::take(&mut wire.waiting_finds);
        if visible {
            for find in waiting_finds {
                wire.write_frame(&find.frame.wire())
                    .map_err(|e| e.to_string())?;
            }
        } else {
            for find in waiting_finds {
                let _ = find
                    .reply
                    .try_send(Err(super::failure::cache_read::HIDDEN.into()));
            }
        }
    }
    if hidden {
        wire.hidings += 1;
    }
    if hidden || !wire.body_requested.load(Ordering::Acquire) {
        wire.codec.release_spare();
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
                version: codec.protocol(),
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

enum PaneConnection {
    FirstSend(ipc::PaneChatStart),
    Resume(ipc::PaneResumeOrigin),
}

enum AttachmentTarget {
    Upgrade(Box<Session>),
    Exact,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WindowEnvironment {
    Inherit,
    Withhold,
}

impl ClientHandle {
    /// A handle whose snapshot the UI can render without a daemon.
    ///
    /// The peer sockets are kept open for the process lifetime so dropping the
    /// handle does not look like a protocol failure to a test that only draws.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn fixture(session: Session, snapshot: Snapshot) -> Self {
        let (handle, peer) = Self::fixture_with_peer(session, snapshot);
        std::mem::forget(peer);
        handle
    }

    /// [`Self::fixture`], with the daemon's end of its connection, where a
    /// test reads what the handle sent. Nothing answers it.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn fixture_with_peer(session: Session, snapshot: Snapshot) -> (Self, UnixStream) {
        let retirement = ClientRetirement::shared().expect("start fixture client retirement");
        let body_requested = Arc::new(AtomicBool::new(true));
        let user_item_seen = snapshot
            .items
            .iter()
            .any(|item| item.role == super::Role::User);
        let schedule = ScheduleObservation::new(snapshot.generation, snapshot.schedule.outline());
        let publication = Arc::new(Publications::new(snapshot));
        let (stream, peer) = UnixStream::pair().expect("socket pair");
        let (cancel, cancel_peer) = UnixStream::pair().expect("socket pair");
        let (visibility_tx, visibility_rx) = crossbeam_channel::bounded(1);
        std::mem::forget(cancel_peer);
        std::mem::forget(visibility_rx);
        let proof = HostSessionProof {
            host_session_id: crate::model::HostSessionId::new("fixture-host"),
            boot_id: crate::model::BootId::new("fixture-boot"),
            host_incarnation: crate::model::HostIncarnation::new("fixture-incarnation"),
        };
        let handle = Self {
            inner: Arc::new(Inner::new(
                InnerPayload {
                    id: session.id,
                    session,
                    upgrade_recovery: None,
                    resumed_from: None,
                    proof,
                    turn: None,
                    wire: Arc::new(Mutex::new(Wire {
                        stream,
                        codec: FrameCodec::new(ipc::MAX_FRAME_BYTES),
                        body_requested: body_requested.clone(),
                        announced: false,
                        hidings: 0,
                        waiting_finds: Vec::new(),
                    })),
                    cancel,
                    reads: Arc::new(Reads::new(
                        publication.clone(),
                        body_requested.clone(),
                        false,
                        super::lean::SectionDigests::default(),
                    )),
                    publication,
                    body_requested,
                    user_item_seen: Arc::new(AtomicBool::new(user_item_seen)),
                    prompt_accepted: Arc::new(AtomicBool::new(false)),
                    activity: Arc::new(Mutex::new(ActivityObservation {
                        generation: 0,
                        state: ActivityState::Idle,
                        background: None,
                        pending: false,
                    })),
                    observed: Arc::new(Mutex::new(OutputObservation::default())),
                    account_usage: Arc::default(),
                    limit: Arc::default(),
                    agent_addresses: Arc::default(),
                    schedule: Arc::new(Mutex::new(schedule)),
                    next: Arc::new(AtomicU64::new(1)),
                    places: Arc::default(),
                    alive: Arc::new(AtomicBool::new(true)),
                    left: Arc::default(),
                    visible: Arc::new(AtomicBool::new(true)),
                    wake: Arc::new(|_| {}),
                    reader: Mutex::new(None),
                    pending: Arc::new(Mutex::new(BTreeMap::new())),
                    file_pending: Arc::new(Mutex::new(BTreeMap::new())),
                    find_pending: Arc::default(),
                    can_find: false,
                    can_stop_seen: false,
                    can_stop_tasks: false,
                    can_tell_resumes: false,
                    can_branch_before: false,
                    asked_branches_before: AtomicBool::new(false),
                    branches_before: std::sync::OnceLock::new(),
                    asked_stops_tasks: AtomicBool::new(false),
                    stops_tasks: std::sync::OnceLock::new(),
                    text_copy_pending: Arc::new(Mutex::new(BTreeMap::new())),
                    text_copies: AtomicUsize::new(0),
                    visibility_tx,
                    visibility_worker: Mutex::new(None),
                    presence: Arc::default(),
                    retirement_complete: None,
                },
                retirement,
            )),
        };
        (handle, peer)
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
            wake,
        )
    }

    /// Publishes `snapshot` as the reader thread would on a presentation
    /// frame, so a test can stream a transcript into a surface.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn publish_snapshot_for_test(&self, snapshot: Snapshot) {
        self.install_snapshot_for_test(snapshot);
        self.deliver_unchanged_for_test();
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
        self.deliver_unchanged_for_test();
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

    /// Records an activity edge from after what is held, as the reader thread
    /// would, and says whether it would have woken the surface.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn observe_activity_for_test(&self, state: ActivityState) -> bool {
        let mut activity = self
            .inner
            .activity
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let held = self.inner.publication.current.load().snapshot.generation;
        let generation = activity.generation.max(held + 1);
        activity.observe(generation, state, None)
    }

    /// Records that a hidden conversation said more, as the reader thread
    /// would, and says whether it would have woken the surface.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn observe_output_for_test(&self) -> bool {
        self.inner
            .observed
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .observe_current()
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

    /// [`Self::disconnect_for_test`], after the daemon said that it leaves.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn leave_for_test(&self) {
        self.inner.left.store(true, Ordering::Release);
        self.disconnect_for_test();
    }

    /// Has a fixture nobody shares yet be connected to `turn` of its daemon.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn set_turn_for_test(&mut self, turn: crate::model::DaemonTurn) {
        Arc::get_mut(&mut self.inner).unwrap().turn = Some(turn);
    }

    /// Deliver a full snapshot the way the reader thread takes a daemon's
    /// `ChatSnapshot` reply, sharing unchanged items with a kept body.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn deliver_snapshot_for_test(&self, snapshot: Snapshot) {
        self.inner
            .publication
            .replace(snapshot, &self.inner.body_requested, false, false);
        self.deliver_unchanged_for_test();
    }

    /// Deliver the reply that says nothing changed since what is held.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn deliver_unchanged_for_test(&self) {
        self.inner.reads.catch_up(&self.inner.visible);
    }

    /// Whether a read asked for with [`Self::read_ahead`] is still to come.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn reads_ahead_for_test(&self) -> bool {
        self.inner.reads.reads_ahead()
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

    pub fn connect(
        endpoint: DeviceEndpoint,
        session: Session,
        intent: Intent,
        source: Option<HostSessionProof>,
        terminate_source: bool,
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
            None,
            None,
            wake,
        )
    }

    /// Like [`Self::connect`], without overlaying this window's environment
    /// over the daemon's. Used when taking over a terminal's conversation so a
    /// window started with a different API key does not replace the terminal's
    /// account settings.
    pub fn connect_without_window_environment(
        endpoint: DeviceEndpoint,
        session: Session,
        intent: Intent,
        wake: impl Fn(Wake) + Send + Sync + 'static,
    ) -> Result<Self, StartFailure> {
        Self::connect_on_with_pane_and_environment(
            endpoint,
            chat_stream(endpoint, intent)?,
            session,
            intent,
            None,
            false,
            None,
            None,
            None,
            WindowEnvironment::Withhold,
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
            Some(AttachmentTarget::Exact),
            wake,
        )
    }

    /// Reads the saved conversation `launch` names, under an identity of its
    /// own, so whichever chat last wrote it is neither attached nor ended.
    /// Only a daemon that is already running is asked, and no provider starts.
    pub fn open_saved_history(
        endpoint: DeviceEndpoint,
        launch: super::Launch,
        wake: impl Fn(Wake) + Send + Sync + 'static,
    ) -> Result<Self, StartFailure> {
        Self::connect_on(
            endpoint,
            chat_stream(endpoint, Intent::RestoreExisting)?,
            Session {
                id: crate::model::TerminalId::new(),
                launch,
                proof: None,
                terminal: None,
                owned_codex_listener: None,
                native_continuity: super::NativeContinuity::ReconnectOnly,
            },
            Intent::OpenHistory,
            None,
            false,
            None,
            None,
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
            Some(PaneConnection::Resume(origin)),
            wake,
        )
    }

    /// Like [`Self::resume_in_pane`], without overlaying this window's
    /// environment over the daemon's.
    pub fn resume_in_pane_without_window_environment(
        endpoint: DeviceEndpoint,
        origin: ipc::PaneResumeOrigin,
        session: Session,
        intent: Intent,
        wake: impl Fn(Wake) + Send + Sync + 'static,
    ) -> Result<Self, StartFailure> {
        Self::connect_on_with_pane_and_environment(
            endpoint,
            chat_stream(endpoint, intent)?,
            session,
            intent,
            None,
            false,
            None,
            None,
            Some(PaneConnection::Resume(origin)),
            WindowEnvironment::Withhold,
            wake,
        )
    }

    /// Attach only the exact canonical replacement authenticated from this
    /// saved source. Unlike ordinary restore, this never starts a provider.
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
        let wake: Arc<dyn Fn(Wake) + Send + Sync> = Arc::new(wake);
        let stream = chat_stream(endpoint, Intent::Start)?;
        Self::ask_to_move(endpoint, stream, source, replacement, None, &wake)
            .map_err(|failure| failure.failure)
    }

    /// Asks the daemon over `stream` to continue `source`'s conversation as
    /// `replacement`. An answer that never came doesn't say that it didn't, so
    /// this then looks for the conversation there.
    fn ask_to_move(
        endpoint: DeviceEndpoint,
        stream: impl Into<ChatStream>,
        source: Session,
        replacement: Session,
        automatic: Option<(u64, SwitchCancel)>,
        wake: &Arc<dyn Fn(Wake) + Send + Sync>,
    ) -> Result<Self, MoveFailure> {
        let asked = Cell::new(None);
        let cancel = automatic.as_ref().map(|(_, cancel)| cancel.clone());
        let answer = {
            let wake = Arc::clone(wake);
            Self::connect_on(
                endpoint,
                stream,
                replacement.clone(),
                Intent::Start,
                None,
                false,
                Some(AccountMove {
                    source: source.clone(),
                    automatic,
                    asked: &asked,
                }),
                None,
                move |change| wake(change),
            )
        };
        let failure = match answer {
            Ok(handle) => return Ok(handle),
            Err(failure) => failure,
        };
        let Some(asked) = asked.get() else {
            return Err(MoveFailure {
                failure,
                unanswered: false,
            });
        };
        tracing::warn!(chat = %replacement.id, reason = %failure.message, "an account switch went unanswered; looking for the conversation it moves");
        let until = (asked + CHAT_ATTACH_TIMEOUT).max(Instant::now() + LOST_MOVE);
        let cancelled = || cancel.as_ref().is_some_and(SwitchCancel::cancelled);
        let wake = Arc::clone(wake);
        find_moved(&source, until, LOST_MOVE_LOOK, cancelled, move || {
            // The window hears only of the connection it is given.
            let given = Arc::new(AtomicBool::new(false));
            let (wake, told) = (Arc::clone(&wake), Arc::clone(&given));
            let handle = Self::connect_on(
                endpoint,
                chat_stream(endpoint, Intent::RestoreExisting)?,
                replacement.clone(),
                Intent::RestoreExisting,
                None,
                false,
                None,
                None,
                move |change| {
                    if told.load(Ordering::Acquire) {
                        wake(change);
                    }
                },
            )?;
            Ok((handle, given))
        })
        .ok_or(MoveFailure {
            failure,
            unanswered: true,
        })
    }

    /// Moves this idle conversation, saved as `source`, to `replacement`'s
    /// account before a send made while it showed `shown`, unless `cancel`
    /// takes the send back first.
    pub fn switch_account(
        &self,
        endpoint: DeviceEndpoint,
        source: Session,
        replacement: Session,
        shown: &Snapshot,
        cancel: SwitchCancel,
        wake: impl Fn(Wake) + Send + Sync + 'static,
    ) -> Result<Self, StartFailure> {
        let wake = Arc::new(wake);
        self.ask_until_current(shown, &cancel, |generation| {
            let wake = Arc::clone(&wake);
            Self::ask_to_switch(
                endpoint,
                source.clone(),
                replacement.clone(),
                generation,
                cancel.clone(),
                move |change| wake(change),
            )
        })
    }

    /// Asks for a switch from the state in `shown`, and again from this
    /// conversation's newer one where the daemon finds the first out of date.
    ///
    /// A turn's last reports, such as its final usage, can follow its end, so
    /// a send right after it names a state that has just passed. The switch
    /// is still the one the person asked for while no other turn has begun
    /// and the settings it takes along are those they saw. The daemon judges
    /// each state afresh, so one with work under way is refused as ever.
    fn ask_until_current<T>(
        &self,
        shown: &Snapshot,
        cancel: &SwitchCancel,
        mut ask: impl FnMut(u64) -> Result<T, StartFailure>,
    ) -> Result<T, StartFailure> {
        let mut generation = shown.generation;
        for _ in 1..SWITCH_ASKS {
            let refused = match ask(generation) {
                Err(failure)
                    if failure.recovery == super::Recovery::NotAdmitted
                        && failure.message == super::failure::ACCOUNT_SWITCH_OUTDATED =>
                {
                    failure
                }
                answered => return answered,
            };
            cancel.ask_again();
            // The newer state arrives over this conversation's own
            // connection, which the refusal can overtake.
            let deadline = Instant::now() + SWITCH_NEWER_STATE;
            let newer = loop {
                let current = self.snapshot();
                if current.generation != generation {
                    break current;
                }
                if cancel.cancelled() {
                    return Err(switch_withdrawn());
                }
                if !self.is_connected() || Instant::now() >= deadline {
                    return Err(refused);
                }
                thread::sleep(Duration::from_millis(10));
            };
            if newer.exited
                || newer.turn_generation != shown.turn_generation
                || newer.permission_mode != shown.permission_mode
                || newer.selected_model != shown.selected_model
                || newer.reasoning != shown.reasoning
                || newer.fast_mode != shown.fast_mode
            {
                return Err(refused);
            }
            generation = newer.generation;
        }
        ask(generation)
    }

    /// Asks the daemon once for the switch of [`Self::switch_account`].
    fn ask_to_switch(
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
        let wake: Arc<dyn Fn(Wake) + Send + Sync> = Arc::new(wake);
        Self::ask_to_move(
            endpoint,
            ready,
            source,
            replacement,
            Some((generation, cancel)),
            &wake,
        )
        .map_err(MoveFailure::of_switch)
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
        account_recovery: Option<AccountMove<'_>>,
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
        account_recovery: Option<AccountMove<'_>>,
        attachment: Option<AttachmentTarget>,
        pane: Option<PaneConnection>,
        wake: impl Fn(Wake) + Send + Sync + 'static,
    ) -> Result<Self, StartFailure> {
        Self::connect_on_with_pane_and_environment(
            endpoint,
            stream,
            session,
            intent,
            source,
            terminate_source,
            account_recovery,
            attachment,
            pane,
            WindowEnvironment::Inherit,
            wake,
        )
    }

    fn connect_on_with_pane_and_environment(
        endpoint: DeviceEndpoint,
        stream: impl Into<ChatStream>,
        session: Session,
        intent: Intent,
        source: Option<HostSessionProof>,
        terminate_source: bool,
        account_recovery: Option<AccountMove<'_>>,
        attachment: Option<AttachmentTarget>,
        pane: Option<PaneConnection>,
        window_environment: WindowEnvironment,
        wake: impl Fn(Wake) + Send + Sync + 'static,
    ) -> Result<Self, StartFailure> {
        let allow_window_environment = window_environment == WindowEnvironment::Inherit;
        let (pane, resume_origin) = match pane {
            Some(PaneConnection::FirstSend(pane)) => (Some(pane), None),
            Some(PaneConnection::Resume(origin)) => (None, Some(origin)),
            None => (None, None),
        };
        let resume_origin = resume_origin.as_ref();
        // Nothing has been asked of the daemon until the request below is
        // written. A switch that fails before then moved nothing.
        let unasked = account_recovery.is_some();
        let move_asked = account_recovery.as_ref().map(|moving| moving.asked);
        let switch_cancel = account_recovery
            .as_ref()
            .and_then(|moving| moving.automatic.as_ref())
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
            && (source.is_some() || terminate_source || account_recovery.is_some())
        {
            return Err("Recovery restoration may only attach existing conversations".into());
        }
        if intent == Intent::OpenHistory
            && (source.is_some()
                || terminate_source
                || account_recovery.is_some()
                || attachment.is_some()
                || pane.is_some()
                || resume_origin.is_some()
                || session.terminal.is_some()
                || session.owned_codex_listener.is_some()
                || session.native_continuity.retains_provider()
                || !session.launch.opens_saved_history())
        {
            return Err("Read-only history must name a saved Claude or Codex conversation".into());
        }
        let parked_codex_retry =
            intent == Intent::RetryStart && is_parked_codex_retry_source(&session);
        if intent == Intent::RetryStart
            && (source.is_some()
                || terminate_source
                || account_recovery.is_some()
                || attachment.is_some()
                || session.terminal.is_some()
                || session.launch.session_id.is_none()
                || (session.native_continuity.retains_provider() && !parked_codex_retry))
        {
            return Err("Only an exact explicit history start can be retried".into());
        }
        let retained_resume = session.native_continuity.is_retained_actor();
        let direct_acp_resume = session.launch.provider.speaks_acp() && session.terminal.is_none();
        if intent == Intent::Resume
            && (source.is_some()
                || terminate_source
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
        let (mut stream, DaemonRun { proof, turn }, capabilities) =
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
        let can_resolve_existing =
            capabilities.contains(ipc::named::ResolveExistingChat::CAPABILITY);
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
            Lean(ipc::named::NamedEnvelope),
        }
        impl AttachRequest {
            fn baseline(request: ClientRequest) -> Self {
                Self::Baseline(Box::new(request))
            }
        }
        let request = if open_history {
            if capabilities.contains(ipc::named::ChatAttachLean::CAPABILITY) {
                AttachRequest::Lean(
                    ipc::named::NamedEnvelope::new(
                        codec.protocol(),
                        attach_request,
                        proof.clone(),
                        ipc::named::ChatAttachLean::CAPABILITY,
                        ipc::named::ChatAttachLean {
                            session,
                            open_history: true,
                        },
                    )
                    .map_err(|error| error.to_string())?,
                )
            } else {
                AttachRequest::History(
                    ipc::named::NamedEnvelope::new(
                        codec.protocol(),
                        attach_request,
                        proof.clone(),
                        ipc::named::ChatOpenHistory::CAPABILITY,
                        ipc::named::ChatOpenHistory { session },
                    )
                    .map_err(|error| error.to_string())?,
                )
            }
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
        } else if let Some(AccountMove {
            source, automatic, ..
        }) = account_recovery
        {
            let execution_environment = native_environment(&session, true, capabilities);
            AttachRequest::baseline(ClientRequest::ChatRecoverAccount {
                source,
                replacement: session,
                idle_generation: automatic.map(|(generation, _)| generation),
                execution_environment,
            })
        } else if let Some(source) = &direct_resume {
            AttachRequest::baseline(resume_direct(
                &mut stream,
                &mut codec,
                &mut attach_request,
                &proof,
                source,
                wake.as_ref(),
                capabilities,
                allow_window_environment,
            )?)
        } else if intent == Intent::Resume {
            // Only this daemon's own proof names the ended actor it still
            // holds. A card from an earlier incarnation has no actor here to
            // retire, and its ordinary restore already resumes it from disk.
            AttachRequest::baseline(if session.proof.as_ref() != Some(&proof) {
                restore_with_environment(
                    &mut stream,
                    &mut codec,
                    &mut attach_request,
                    &proof,
                    session,
                    &mut upgrade_recovery,
                    &mut resumed_from,
                    Intent::Restore,
                    capabilities,
                    resume_origin,
                    wake.as_ref(),
                    allow_window_environment,
                )?
            } else {
                resume_retained(
                    &mut stream,
                    &mut codec,
                    &mut attach_request,
                    &proof,
                    session,
                    &mut resumed_from,
                    None,
                    resume_origin,
                    wake.as_ref(),
                    capabilities,
                    allow_window_environment,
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
                        version: codec.protocol(),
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
            let execution_environment =
                native_environment(&prepared, allow_window_environment, capabilities);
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
            let execution_environment = native_environment(
                &session,
                allow_window_environment && source.is_none(),
                capabilities,
            );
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
            AttachRequest::baseline(restore_with_environment(
                &mut stream,
                &mut codec,
                &mut attach_request,
                &proof,
                session,
                &mut upgrade_recovery,
                &mut resumed_from,
                intent,
                capabilities,
                resume_origin,
                wake.as_ref(),
                allow_window_environment,
            )?)
        };
        let request = match request {
            AttachRequest::Baseline(inner)
                if capabilities.contains(ipc::named::ChatAttachLean::CAPABILITY)
                    && matches!(*inner, ClientRequest::ChatAttach { .. }) =>
            {
                let ClientRequest::ChatAttach { session } = *inner else {
                    unreachable!();
                };
                AttachRequest::Lean(
                    ipc::named::NamedEnvelope::new(
                        codec.protocol(),
                        attach_request,
                        proof.clone(),
                        ipc::named::ChatAttachLean::CAPABILITY,
                        ipc::named::ChatAttachLean {
                            session,
                            open_history: false,
                        },
                    )
                    .map_err(|error| error.to_string())?,
                )
            }
            other => other,
        };
        let is_lean_attach = matches!(request, AttachRequest::Lean(_));
        let baseline = match &request {
            AttachRequest::Baseline(request) => Some(request.as_ref()),
            AttachRequest::History(_) | AttachRequest::Lean(_) => None,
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
        if let Some(asked) = move_asked {
            asked.set(Some(Instant::now()));
        }
        let mut writer = DeadlineWriter::new(&mut stream, Instant::now() + CHAT_IO_TIMEOUT);
        let sent = match request {
            AttachRequest::Baseline(request) => codec.write(
                &mut writer,
                &ClientEnvelope {
                    version: codec.protocol(),
                    request_id: attach_request,
                    proof: Some(proof.clone()),
                    request: *request,
                },
            ),
            AttachRequest::History(history) | AttachRequest::Lean(history) => {
                codec.write(&mut writer, &history.wire())
            }
        };
        sent.map_err(|error| {
            // Cancelling closed the write side under the request, so
            // the daemon read at most part of it and did nothing.
            if switch_cancel.as_ref().is_some_and(SwitchCancel::cancelled) {
                if let Some(asked) = move_asked {
                    asked.set(None);
                }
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
        let mut early_side_answers = Vec::new();
        let mut ended_queues = VecDeque::new();
        let mut seen_queue_executions = [None; 2];
        let mut attach_deadline = Instant::now() + CHAT_ATTACH_TIMEOUT;
        let mut lean_sections: Option<super::lean::SectionDigests> = None;
        let (session, mut initial) = loop {
            #[cfg(feature = "ui")]
            let health_request = crate::daemon_health::begin();
            let mut reader = DeadlineReader::new(&mut stream, attach_deadline);
            let frame = codec.read_decoding(&mut reader, |payload| {
                if is_lean_attach {
                    read_lean_attachment(payload, attach_request, &mut lean_sections)
                } else if open_history {
                    read_history_attachment(payload, attach_request)
                } else {
                    ipc::named::Frame::decode(payload)?.baseline()
                }
            });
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
            if envelope.version != codec.protocol() {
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
                    background,
                } if chat_id == id && envelope.request_id.is_none() => {
                    early_activity = Some((generation, state, background));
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
                ServerMessage::ChatSideAnswer { chat_id, answer }
                    if chat_id == id && envelope.request_id.is_none() =>
                {
                    early_side_answers.push(answer);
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
                    if let Some(asked) = move_asked {
                        asked.set(None);
                    }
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
                                    version: codec.protocol(),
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
                ServerMessage::HostShuttingDown => return Err("Daemon disconnected".into()),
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
        let mut requests = FrameCodec::new(ipc::MAX_CLIENT_FRAME_BYTES);
        requests.speak(codec.protocol());
        let wire = Arc::new(Mutex::new(Wire {
            stream,
            codec: requests,
            body_requested: body_requested.clone(),
            announced: false,
            hidings: 0,
            waiting_finds: Vec::new(),
        }));
        let mut activity = ActivityObservation {
            generation: initial.generation,
            state: initial.activity(),
            background: initial.background(),
            pending: false,
        };
        if let Some((generation, state, background)) = early_activity {
            activity.observe(generation, state, background);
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
        // a hidden pane keeps this body without preparing it, for when it is
        // shown, or releases it.
        tracing::trace!(target: "cagents::memory", process_id = std::process::id(), owner = "chat_client", chat_id = %session.id, resident_bytes = initial.transcript_bytes());
        let user_item_seen = Arc::new(AtomicBool::new(
            initial
                .items
                .iter()
                .any(|item| item.role == super::Role::User),
        ));
        let prompt_accepted = Arc::new(AtomicBool::new(false));
        let initial_sections = lean_sections.unwrap_or_else(|| {
            let summaries: Vec<_> = initial
                .subagents
                .iter()
                .map(|agent| {
                    super::lean::SubagentSummary::from_subagent(session.launch.provider, agent)
                })
                .collect();
            super::lean::SectionDigests::of(&initial, &summaries)
        });
        let publication = Arc::new(Publications::new(initial));
        let next = Arc::new(AtomicU64::new(attach_request + 1));
        let alive = Arc::new(AtomicBool::new(true));
        let left = Arc::new(AtomicBool::new(false));
        let visible = Arc::new(AtomicBool::new(false));
        let reads = Arc::new(Reads::new(
            publication.clone(),
            body_requested.clone(),
            capabilities.contains(ipc::named::ChatReadLean::CAPABILITY),
            initial_sections,
        ));
        let pending: Pending = Arc::new(Mutex::new(BTreeMap::new()));
        let file_pending: FilePending = Arc::new(Mutex::new(BTreeMap::new()));
        let find_pending = FindPending::default();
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
                turn,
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
                places: Arc::default(),
                alive: alive.clone(),
                left: left.clone(),
                wake: wake.clone(),
                visible: visible.clone(),
                reads: reads.clone(),
                reader: Mutex::new(None),
                pending: pending.clone(),
                file_pending: file_pending.clone(),
                find_pending: find_pending.clone(),
                can_find: capabilities.contains(ipc::named::ChatFind::CAPABILITY),
                can_stop_seen: capabilities.contains(ipc::named::ChatStop::CAPABILITY),
                can_stop_tasks: capabilities.contains(ipc::named::ChatTaskStop::CAPABILITY),
                can_tell_resumes: capabilities
                    .contains(ipc::named::ChatResumesAfterStop::CAPABILITY),
                can_branch_before: capabilities.contains(ipc::named::ChatBranchBefore::CAPABILITY),
                asked_branches_before: AtomicBool::new(false),
                branches_before: std::sync::OnceLock::new(),
                asked_stops_tasks: AtomicBool::new(false),
                stops_tasks: std::sync::OnceLock::new(),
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
        let visibility_reads = reads.clone();
        let visibility_worker = thread::Builder::new()
            .name(format!("chat-visibility-{id}"))
            .spawn(move || {
                trace_worker_stack("chat_visibility");
                // The daemon starts out knowing of no follow-ups held here.
                let mut holds_followups = false;
                // Whether the daemon was told the chat is hidden since the
                // last read made for showing it.
                let mut fell_behind = false;
                while visibility_rx.recv().is_ok() {
                    if !visibility_alive.load(Ordering::Acquire) {
                        break;
                    }
                    // Read first: whoever sets it does so before the hold.
                    let wrote = presence.wrote.swap(false, Ordering::AcqRel);
                    let held = presence.holds_followups.load(Ordering::Acquire);
                    let shown = presence.visibility.swap(false, Ordering::AcqRel).then(|| {
                        visibility_value.load(Ordering::Acquire) || visibility_reads.reads_ahead()
                    });
                    match shown {
                        Some(false) => fell_behind = true,
                        // What was held when the daemon stopped announcing
                        // changes may be old, so ask for them right behind
                        // the visible frame. The daemon announces a change
                        // for that frame too, and the read this makes finds
                        // nothing newer.
                        // One shown again before the daemon heard it was
                        // hidden ignored what was announced meanwhile.
                        Some(true)
                            if std::mem::take(&mut fell_behind)
                                || visibility_reads.left_behind() =>
                        {
                            visibility_reads.mark_due();
                        }
                        _ => {}
                    }
                    let requests = [
                        (held != holds_followups || wrote && held)
                            .then_some(ClientRequest::ChatHoldsFollowups { chat_id: id, held }),
                        shown.map(|visible| ClientRequest::ChatVisibility {
                            chat_id: id,
                            visible,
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
                    let sent = sent.and_then(|()| {
                        visibility_reads.send_due(
                            &visibility_wire,
                            &visibility_proof,
                            &visibility_next,
                            id,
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
        let presence = inner.presence.clone();
        // Ready consumes any pre-attachment unread edge; do not publish a wake
        // before the UI has installed the matching runtime generation.
        let worker = thread::Builder::new().name(format!("chat-client-{id}")).spawn(move || {
            trace_worker_stack("chat_reader");
            let shown = || visible.load(Ordering::Acquire);
            let reading = || shown() || reads.reads_ahead();
            // The daemon hears that a chat read ahead is hidden again.
            // Returns whether this was the end of such a read.
            let answered = |failed| {
                let ahead = reads.answered(failed) && !shown();
                if ahead {
                    presence.visibility.store(true, Ordering::Release);
                    let _ = visibility_stop.try_send(());
                }
                ahead
            };
            publication.bind_source_thread();
            for answer in early_side_answers {
                wake(Wake::SideAnswer(answer));
            }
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
                let envelope: ServerEnvelope = match codec.read_decoding(&mut reader_stream, ipc::named::Frame::decode) {
                    Ok(Some(ipc::named::Frame::Baseline(envelope))) => envelope,
                    // A search, the two kinds of Stop, whether a stopped chat
                    // resumes and a conversation from before a message are asked
                    // by name here, and whoever asked may have stopped waiting.
                    Ok(Some(ipc::named::Frame::Named(answer))) => {
                        if answer.version != codec.protocol() || answer.proof != proof { break "Chat daemon identity/version changed; refusing replacement".into(); }
                        if ipc::named::Leaving::is_said_by(&answer) {
                            left.store(true, Ordering::Release);
                            break "Chat daemon is shutting down".into();
                        }
                        if answer.capability() == Some(ipc::named::ChatReadLean::CAPABILITY)
                            && reads.pending().is_some_and(|pending| pending.id == answer.request_id)
                        {
                            unanswered = None;
                            match answer.decode_payload::<super::lean::ReadReply>() {
                                Ok(super::lean::ReadReply::Unchanged) => {
                                    if body_requested.load(Ordering::Acquire)
                                        && !publication.current.load().resident
                                    {
                                        reads.resync();
                                    } else if reads.catch_up(&visible) {
                                        wake(Wake::Changed);
                                    }
                                    answered(false);
                                }
                                Ok(super::lean::ReadReply::Subagent {
                                    generation,
                                    id: subagent_id,
                                    items,
                                }) => {
                                    let (base, revision) = publication.capture();
                                    let mut published = false;
                                    if base.resident && base.snapshot.generation == generation {
                                        let mut next = (*base.snapshot).clone();
                                        if let Some(agent) = next
                                            .subagents
                                            .iter_mut()
                                            .find(|agent| agent.id == subagent_id)
                                        {
                                            agent.items = items;
                                        }
                                        let full = Publication::next(
                                            &base,
                                            next,
                                            true,
                                            base.lineage.clone(),
                                        );
                                        let metadata = full.hidden.as_ref().unwrap().clone();
                                        published = publication
                                            .publish(
                                                &base,
                                                revision,
                                                &body_requested,
                                                Some(full),
                                                metadata,
                                                false,
                                            )
                                            .is_some();
                                        if published && shown() {
                                            wake(Wake::Changed);
                                        }
                                    }
                                    if !published {
                                        if !base.resident && body_requested.load(Ordering::Acquire)
                                        {
                                            reads.resync();
                                        } else {
                                            reads.mark_due();
                                        }
                                    }
                                    answered(false);
                                }
                                Ok(super::lean::ReadReply::Snapshot {
                                    snapshot,
                                    subagents,
                                    sections,
                                    focused_child,
                                }) => {
                                    let mut update = *snapshot;
                                    let prev_snap = publication.current.load();
                                    super::lean::install_stripped_snapshot(
                                        &mut update,
                                        subagents,
                                        focused_child,
                                        Some(&prev_snap.snapshot),
                                    );
                                    reads.set_sections(sections);
                                    reads.state().resync = false;
                                    user_item_seen.fetch_or(
                                        update.items.iter().any(|item| item.role == super::Role::User),
                                        Ordering::AcqRel,
                                    );
                                    let previous_bytes = prev_snap.body_bytes;
                                    let resident =
                                        publication.replace(update, &body_requested, true, false);
                                    let state = publication.current.load();
                                    if resident != Some(true)
                                        && body_requested.load(Ordering::Acquire)
                                    {
                                        reads.resync();
                                    }
                                    if shown() {
                                        reads.catch_up(&visible);
                                        wake(Wake::Changed);
                                    } else if state.body_bytes > previous_bytes {
                                        wake(Wake::HiddenBodyGrew);
                                    }
                                    answered(false);
                                }
                                Ok(super::lean::ReadReply::Delta(update)) => {
                                    let (base, revision) = publication.capture();
                                    let prev_sections = reads.sections();
                                    let focused_subagent = reads.focused_subagent();
                                    let observed_user = update.changes.iter().any(|change| {
                                        let (super::presentation::ItemChange::Replace(item)
                                        | super::presentation::ItemChange::Append { item, .. }) =
                                            change;
                                        item.role == super::Role::User
                                    });
                                    let retain_body =
                                        body_requested.load(Ordering::Acquire) && base.resident;
                                    let derived = if retain_body {
                                        let candidates =
                                            append::Lineage::candidates_lean(&update, &base.snapshot);
                                        update
                                            .apply(
                                                &base.snapshot,
                                                &prev_sections,
                                                focused_subagent.as_deref(),
                                            )
                                            .map(|(next, next_sections)| {
                                                let mut lineage = base.lineage.clone();
                                                lineage.record(candidates, &base.snapshot, &next);
                                                let full =
                                                    Publication::next(&base, next, true, lineage);
                                                let metadata =
                                                    full.hidden.as_ref().unwrap().clone();
                                                (Some(full), metadata, next_sections)
                                            },
                                        )
                                    } else {
                                        update.metadata_for(&base.snapshot, &prev_sections).map(
                                            |(mut metadata, next_sections)| {
                                                metadata.evict_transcript();
                                                (
                                                    None,
                                                    Publication::next(
                                                        &base,
                                                        metadata,
                                                        false,
                                                        append::Lineage::default(),
                                                    ),
                                                    next_sections,
                                                )
                                            },
                                        )
                                    };
                                    let committed = derived.map(|(full, metadata, next_sections)| {
                                        #[cfg(test)]
                                        if full.is_some() {
                                            tests::pause_before_publication(id);
                                        }
                                        let published = publication.publish(
                                            &base,
                                            revision,
                                            &body_requested,
                                            full,
                                            metadata,
                                            false,
                                        );
                                        if published.is_some() {
                                            reads.set_sections(next_sections);
                                        }
                                        published
                                    });
                                    let accepted = matches!(committed, Ok(Some(_)));
                                    user_item_seen
                                        .fetch_or(accepted && observed_user, Ordering::AcqRel);
                                    let state = publication.current.load();
                                    if !accepted
                                        || (body_requested.load(Ordering::Acquire)
                                            && !state.resident)
                                    {
                                        reads.resync();
                                    } else if shown() {
                                        reads.catch_up(&visible);
                                        wake(Wake::Changed);
                                    } else if state.body_bytes > base.body_bytes {
                                        wake(Wake::HiddenBodyGrew);
                                    }
                                    answered(false);
                                }
                                Err(_) => {
                                    reads.resync();
                                    answered(true);
                                }
                            }
                            if reading() {
                                let _ = reads.send_due(&wire, &proof, &next, id);
                            }
                            continue;
                        }
                        if let Some(reply) = find_pending.lock().unwrap_or_else(|p| p.into_inner()).remove(&answer.request_id) {
                            let found = answer.decode_payload::<ipc::named::ChatFindReply>();
                            let _ = reply.try_send(found.map(|found| found.0).map_err(|error| error.to_string()));
                        } else if let Some(command) = pending.lock().unwrap_or_else(|p| p.into_inner()).remove(&answer.request_id) {
                            let taken = if answer.capability() == Some(ipc::named::ChatTaskStop::CAPABILITY) {
                                answer.decode_payload::<ipc::named::ChatTaskStopReply>().map(|reply| match reply {
                                    ipc::named::ChatTaskStopReply::Able(able) => Answer::StopsTasks(able),
                                    ipc::named::ChatTaskStopReply::Stop(outcome) => Answer::Task(outcome),
                                })
                            } else if answer.capability() == Some(ipc::named::ChatResumesAfterStop::CAPABILITY) {
                                answer.decode_payload::<ipc::named::ChatResumesAfterStopReply>().map(|reply| Answer::ResumesAfterStop(reply.resumes))
                            } else if answer.capability() == Some(ipc::named::ChatBranchBefore::CAPABILITY) {
                                answer.decode_payload::<ipc::named::ChatBranchBeforeReply>().map(|reply| match reply {
                                    ipc::named::ChatBranchBeforeReply::Able(able) => Answer::BranchesBefore(able),
                                    ipc::named::ChatBranchBeforeReply::Branched(outcome) => Answer::Branched(outcome),
                                })
                            } else {
                                answer.decode_payload::<ipc::named::ChatStopReply>().map(|taken| if taken.late { Answer::StopCameLate } else { Answer::Done })
                            };
                            let _ = command.reply.try_send(taken.map_err(|error| error.to_string().into()));
                        }
                        continue;
                    }
                    Ok(None) => break "Chat daemon disconnected; exact session retained for reattachment".into(),
                    Err(error) => break format!("Chat daemon frame failed: {error}"),
                };
                if !body_requested.load(Ordering::Acquire) { codec.release_spare(); }
                if envelope.version != codec.protocol() || envelope.proof != proof { break "Chat daemon identity/version changed; refusing replacement".into(); }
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
                            reads.resync();
                            if reading()
                                && let Err(error) = reads.send_due(&wire, &proof, &next, id)
                            {
                                break error;
                            }
                        }
                        if let Some(reply) = envelope.request_id.and_then(|id| pending.lock().unwrap_or_else(|p|p.into_inner()).remove(&id)) {
                            let _ = reply.reply.try_send(Ok(terminal.into()));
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
                            let _ = reply.reply.try_send(Ok(terminal.clone().into()));
                        } else {
                            reply.disconnected("Chat was explicitly closed", Fate::Settled);
                        }
                    }
                    for (_,reply) in std::mem::take(&mut *file_pending.lock().unwrap_or_else(|p|p.into_inner())) {let _=reply.try_send(Err("Chat was explicitly closed".into()));}
                    for (_,reply) in std::mem::take(&mut *find_pending.lock().unwrap_or_else(|p|p.into_inner())) {let _=reply.try_send(Err("Chat was explicitly closed".into()));}
                    for (_,reply) in std::mem::take(&mut *text_copy_pending.lock().unwrap_or_else(|p|p.into_inner())) {let _=reply.try_send(Err("Chat was explicitly closed".into()));}
                    wake(Wake::Changed);
                    return;
                }
                if let Some(reply)=envelope.request_id.and_then(|request|text_copy_pending.lock().unwrap_or_else(|p|p.into_inner()).remove(&request)) {
                    let result = text_copy_response(id, envelope.message);
                    let _=reply.try_send(result);
                    continue;
                }
                if let Some(reply) = envelope.request_id.and_then(|request| find_pending.lock().unwrap_or_else(|p| p.into_inner()).remove(&request)) {
                    let _ = reply.try_send(Err(match envelope.message {
                        ServerMessage::Error(error) => error.message,
                        _ => "Unexpected search reply".into(),
                    }));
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
                    let result = match envelope.message { ServerMessage::Response { response: ServerResponse::Accepted | ServerResponse::Detached } => Ok(Answer::Done), ServerMessage::Error(error) => Err(error.into()), _ => Err("Unexpected chat command response".into()) };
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
                    ServerMessage::ChatChanged { chat_id } if chat_id == id && reading() => {
                        reads.mark_due();
                        // The daemon takes a chat read ahead for a visible
                        // one, so this stands for the output it would have
                        // reported of a hidden one.
                        if !shown() && observed.lock().unwrap_or_else(|p| p.into_inner()).observe_current() {
                            wake(Wake::Observed);
                        }
                    },
                    ServerMessage::ChatChanged { chat_id } if chat_id == id => {},
                    ServerMessage::ChatObserved { chat_id, epoch } if chat_id == id => {
                        if !visible.load(Ordering::Acquire)
                            && observed.lock().unwrap_or_else(|p| p.into_inner()).observe(epoch)
                        {
                            wake(Wake::Observed);
                        }
                    },
                    ServerMessage::ChatActivity { chat_id, state, generation, background } if chat_id == id => {
                        let changed = activity.lock().unwrap_or_else(|p| p.into_inner())
                            .observe(generation, state, background);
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
                        // The daemon tells of the same limit again, or of
                        // none, when what the conversation does next changes.
                        *limit.lock().unwrap_or_else(|p| p.into_inner()) = judged;
                        wake(Wake::Limit);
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
                        unanswered = None;
                        if let Some(update) = update {
                            reads.state().resync = false;
                            user_item_seen.fetch_or(update.items.iter().any(|item| item.role == super::Role::User), Ordering::AcqRel);
                            let previous_bytes = publication.current.load().body_bytes;
                            let resident = publication.replace(update, &body_requested, true, false);
                            let state = publication.current.load();
                            tracing::trace!(target: "cagents::memory", process_id = std::process::id(), owner = "chat_client", chat_id = %id,
                                resident_bytes = state.body_bytes);
                            if resident != Some(true) && body_requested.load(Ordering::Acquire) {
                                reads.resync();
                            }
                            if shown() { reads.catch_up(&visible); wake(Wake::Changed); }
                            else if state.body_bytes > previous_bytes { wake(Wake::HiddenBodyGrew); }
                        } else if body_requested.load(Ordering::Acquire) && !publication.current.load().resident {
                            // A conditional read was already in flight at hide.
                            // Its unchanged response cannot hydrate an evicted base.
                            reads.resync();
                        } else if reads.catch_up(&visible) {
                            // Nothing was missed, which the surface can't tell
                            // from an answer that is still to come.
                            wake(Wake::Changed);
                        }
                        answered(false);
                    },
                    ServerMessage::Response { response: ServerResponse::ChatUpdate { chat_id, update } } if chat_id == id => {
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
                        let state = publication.current.load();
                        if !accepted || (body_requested.load(Ordering::Acquire) && !state.resident) {
                            reads.resync();
                        } else if shown() { reads.catch_up(&visible); wake(Wake::Changed); }
                        else if state.body_bytes > base.body_bytes { wake(Wake::HiddenBodyGrew); }
                        answered(false);
                        tracing::trace!(target: "cagents::memory", process_id = std::process::id(), owner = "chat_client", chat_id = %id,
                            resident_bytes = state.body_bytes);
                    },
                    ServerMessage::Error(error)
                        if reads.pending().is_some_and(|sent| sent.overtaken(envelope.request_id, &error, &wire)) =>
                    {
                        // The daemon refused a read that a hide overtook, so
                        // a kept body is not marked with an error it no
                        // longer has. If the chat is visible again by now,
                        // read again; otherwise showing it will.
                        answered(false);
                        reads.mark_due();
                    },
                    // Nothing more comes of this connection, so it ends as one
                    // that was lost: whoever shows the chat attaches again and
                    // finds what it left, as the transcript of a finished run.
                    ServerMessage::Error(error) if error.message == super::failure::NOT_HOSTED => break error.message,
                    ServerMessage::Error(error) => {
                        // The failure is this reader's, not the daemon's:
                        // the next read asks for everything, so an unchanged
                        // conversation still replaces it.
                        reads.state().resync = true;
                        // Nobody asked to see a chat read ahead, and showing
                        // it reads it again, so its failure is not reported.
                        let unasked = answered(true);
                        // A busy agent's process misses a read now and then,
                        // and the daemon asks for another shortly. Keep
                        // showing the conversation until it has missed them
                        // for a while.
                        let quiet = unasked || error.retryable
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
                if reading()
                    && let Err(error) = reads.send_due(&wire, &proof, &next, id)
                {
                    break error;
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
            let fate = if left.load(Ordering::Acquire) { Fate::NotTaken } else { Fate::Unknown };
            for (_, reply) in std::mem::take(&mut *pending.lock().unwrap_or_else(|p| p.into_inner())) {
                reply.disconnected(&failure, fate);
            }
            for (_,reply) in std::mem::take(&mut *file_pending.lock().unwrap_or_else(|p|p.into_inner())) {
                let _=reply.try_send(Err(failure.clone()));
            }
            for (_,reply) in std::mem::take(&mut *find_pending.lock().unwrap_or_else(|p|p.into_inner())) {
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
    /// Whether the connection ended because the daemon let another take its
    /// place.
    pub fn daemon_left(&self) -> bool {
        self.inner.left.load(Ordering::Acquire)
    }

    /// Whether a chat shown again may still hold what it held when it was
    /// hidden: the read made for showing it has not been answered.
    pub fn is_behind(&self) -> bool {
        self.inner.reads.state().behind
    }
    pub fn snapshot(&self) -> Arc<Snapshot> {
        self.inner.publication.current.load().snapshot.clone()
    }
    #[cfg(test)]
    pub(crate) fn snapshot_with_clock(&self) -> (Arc<Snapshot>, Option<SourceClock>) {
        let state = self.inner.publication.current.load();
        (state.snapshot.clone(), state.clock)
    }

    /// Control metadata for a hidden runtime, without borrowing its body. It
    /// is the publication's own copy: many hidden chats update at once, and
    /// the interface reads each.
    /// A disconnected client's final publication must remain readable instead.
    pub fn hidden_snapshot_with_clock(&self) -> Option<(Arc<Snapshot>, Option<SourceClock>)> {
        let state = self.inner.publication.current.load();
        if !self.inner.alive.load(Ordering::Acquire) {
            return None;
        }
        // Only a resident publication has a transcript, and it has its
        // metadata ready beside it.
        let metadata = state.hidden.as_deref().unwrap_or(&state);
        Some((metadata.snapshot.clone(), metadata.clock))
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

    /// The size of the messages this keeps, as [`Snapshot::transcript_bytes`]
    /// counts them, without a look at any of them.
    pub fn body_bytes(&self) -> usize {
        self.inner.publication.current.load().body_bytes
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

    /// The last activity reported, leaving its edge to be taken.
    pub fn activity(&self) -> ActivityState {
        self.inner
            .activity
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .state
    }

    /// The activity, with what goes on for an agent that does nothing
    /// itself, leaving the edge for [`Self::take_activity`].
    pub fn status(&self) -> (ActivityState, Option<Background>) {
        let activity = self
            .inner
            .activity
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        (activity.state, activity.background.clone())
    }

    /// Drains one coalesced activity edge without touching presentation
    /// state, with what goes on for an agent that does nothing itself.
    pub fn take_activity(&self) -> (ActivityState, Option<Background>) {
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
    /// Which run of the daemon this connection is to.
    pub fn run(&self) -> DaemonRun {
        DaemonRun {
            proof: self.inner.proof.clone(),
            turn: self.inner.turn,
        }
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

    /// Sends `request` and waits for its answer. One with a `place` goes once
    /// everything given before it has gone.
    fn request_response(
        &self,
        request: ClientRequest,
        place: Option<Place>,
    ) -> Result<Answer, CommandFailure> {
        let uncertain = match &request {
            ClientRequest::ChatDeliver { .. } => true,
            ClientRequest::ChatCommand { command, .. } => {
                command.awaits_prompt_receipt(self.inner.session.launch.provider)
            }
            _ => false,
        };
        let prompt = matches!(
            &request,
            ClientRequest::ChatCommand {
                command: Command::Prompt { .. },
                ..
            } | ClientRequest::ChatDeliver {
                command: Command::Prompt { .. },
                ..
            }
        );
        self.await_reply(place, uncertain, prompt, REPLY_WAIT, |id| {
            transmit(&self.inner.wire, &self.inner.proof, id, request)
        })
    }

    /// Has `send` write a request under a new ID, and waits for its answer,
    /// as [`Self::request_response`] says. `uncertain` is a request that may
    /// have been taken though no answer came, and `prompt` a message.
    fn await_reply(
        &self,
        place: Option<Place>,
        uncertain: bool,
        prompt: bool,
        wait: Duration,
        send: impl FnOnce(u64) -> Result<(), String>,
    ) -> Result<Answer, CommandFailure> {
        let disconnected = "Chat is disconnected; exact reattachment is required";
        let unsent = |detail: &str| CommandFailure::unanswered(detail, false, Fate::NotTaken);
        if let Some(place) = &place {
            place.reach();
        }
        if !self.is_connected() {
            return Err(unsent(disconnected));
        }
        let id = self.inner.next.fetch_add(1, Ordering::Relaxed);
        let (reply, response) = crossbeam_channel::bounded(1);
        {
            let mut pending = self
                .lock_pending_reply(&self.inner.pending, disconnected)
                .map_err(unsent)?;
            if pending.len() >= 64 {
                return Err("Chat client command capacity reached".into());
            }
            pending.insert(
                id,
                PendingCommand {
                    uncertain,
                    prompt,
                    reply,
                },
            );
        }
        let sent = send(id);
        drop(place);
        let result = sent
            .map_err(|error| {
                if error == super::failure::delivery::OVERSIZED_INPUT {
                    error.into()
                } else {
                    // It didn't arrive whole, and a daemon acts on no less.
                    CommandFailure::unanswered(&error, uncertain, Fate::NotTaken)
                }
            })
            .and_then(|()| {
                response.recv_timeout(wait).map_err(|_| {
                    if uncertain {
                        super::failure::delivery::LOST_DELIVERY_OUTCOME
                    } else {
                        super::failure::REQUEST_UNACKNOWLEDGED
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
        self.request_response(request, None)
            .map(|_| ())
            .map_err(|error| error.failure.message)
    }

    /// The daemon retains and replays the resulting terminal across lost replies.
    /// Credentials stay entirely within the host's native/PTY execution context.
    pub fn return_terminal(&self) -> Result<crate::model::TerminalSession, StartFailure> {
        let request = ClientRequest::ChatReturnTerminal {
            chat_id: self.inner.id,
        };
        let answer = self
            .request_response(request, None)
            .map_err(|error| error.failure)?;
        let Answer::Terminal(terminal) = answer else {
            return Err("Daemon did not return the exact replacement terminal".into());
        };
        if terminal.continuity.live_proof().as_ref() != Some(&self.inner.proof) {
            return Err("Replacement terminal has no matching daemon ownership proof".into());
        }
        Ok(*terminal)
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
    /// The conversation this connection is attached to, as its daemon knows it.
    pub fn id(&self) -> TerminalId {
        self.inner.id
    }
    /// Whether this chat's daemon finds text in a conversation.
    pub fn finds(&self) -> bool {
        self.inner.can_find
    }
    /// Finds text in the whole cached conversation. `None` where the daemon,
    /// or the process that holds the conversation, predates the search. Call
    /// off the UI thread.
    pub fn find(
        &self,
        request: &super::find::Request,
    ) -> Result<Option<super::find::Found>, String> {
        self.find_within(request, FIND_TIMEOUT)
    }
    /// [`Self::find`], for someone who waits no longer than `timeout`.
    pub fn find_within(
        &self,
        request: &super::find::Request,
        timeout: Duration,
    ) -> Result<Option<super::find::Found>, String> {
        match self.ask_find(request)? {
            Some(asked) => asked.wait(timeout),
            None => Ok(None),
        }
    }
    fn ask_find(&self, request: &super::find::Request) -> Result<Option<AskedFind<'_>>, String> {
        if !self.inner.can_find {
            return if self.is_connected() {
                Ok(None)
            } else {
                Err(FIND_DISCONNECTED.into())
            };
        }
        let id = self.inner.next.fetch_add(1, Ordering::Relaxed);
        let (reply, answer) = crossbeam_channel::bounded(1);
        {
            let mut pending =
                self.lock_pending_reply(&self.inner.find_pending, FIND_DISCONNECTED)?;
            if pending.len() >= 64 {
                return Err("Search request capacity reached".into());
            }
            pending.insert(id, reply.clone());
        }
        let mut asked = AskedFind {
            pending: &self.inner.find_pending,
            waits_on: None,
            id,
            answer,
        };
        let mut wire = self.inner.wire.lock().unwrap_or_else(|p| p.into_inner());
        let frame = ipc::named::NamedEnvelope::new(
            wire.codec.protocol(),
            id,
            self.inner.proof.clone(),
            ipc::named::ChatFind::CAPABILITY,
            ipc::named::ChatFind(request.clone()),
        )
        .map_err(|error| error.to_string())?;
        // The daemon refuses a search of a chat it takes to be hidden, and
        // the visibility worker may not have told it otherwise yet.
        if !wire.announced && self.inner.visible.load(Ordering::Acquire) {
            wire.waiting_finds.push(WaitingFind { frame, reply });
            asked.waits_on = Some(&self.inner.wire);
            return Ok(Some(asked));
        }
        wire.write_frame(&frame.wire())
            .map_err(|error| error.to_string())?;
        Ok(Some(asked))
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

    /// Takes a command's place in the order this connection writes them.
    /// Taken where the command is given, it holds that order however late the
    /// thread that sends it runs.
    pub fn place(&self) -> Place {
        self.inner.places.take()
    }

    /// Sends `command` from `place`, after everything given before it, and
    /// once under `key` where it has one, as [`ClientRequest::ChatDeliver`]
    /// describes, so that sending it again after an unknown outcome cannot
    /// deliver it twice. Keeps the daemon's admission classification with a
    /// refused delivery. A keyed one that was written and not answered fails
    /// as an unknown [`super::failure::DeliveryOutcome`], and only then. What a
    /// failure means for sending it again is its [`Fate`].
    pub fn send_from(
        &self,
        place: Place,
        command: Command,
        key: Option<super::DeliveryKey>,
    ) -> Result<(), CommandFailure> {
        let chat_id = self.inner.id;
        let request = match key {
            Some(delivery) => ClientRequest::ChatDeliver {
                chat_id,
                command,
                delivery,
            },
            None => ClientRequest::ChatCommand { chat_id, command },
        };
        self.request_response(request, Some(place)).map(|_| ())
    }

    /// Stops the turn that was on screen in the publication `seen`, from
    /// `place` as [`Self::send_from`] does. The daemon lets a later turn that
    /// has started since run on; one that predates telling them apart stops
    /// whatever runs. Answers whether the Stop came late, and so stopped
    /// nothing.
    pub fn stop_from(&self, place: Place, seen: u64) -> Result<bool, CommandFailure> {
        if !self.inner.can_stop_seen {
            return self
                .send_from(place, Command::Interrupt, None)
                .map(|()| false);
        }
        let stop = ipc::named::ChatStop {
            chat: self.inner.id,
            seen,
        };
        self.await_named(Some(place), false, stop)
            .map(|answer| answer == Answer::StopCameLate)
    }

    /// [`Self::await_reply`] for a request the daemon took on by name.
    fn await_named<O: ipc::named::Operation>(
        &self,
        place: Option<Place>,
        uncertain: bool,
        operation: O,
    ) -> Result<Answer, CommandFailure> {
        self.await_named_within(REPLY_WAIT, place, uncertain, operation)
    }

    fn await_named_within<O: ipc::named::Operation>(
        &self,
        wait: Duration,
        place: Option<Place>,
        uncertain: bool,
        operation: O,
    ) -> Result<Answer, CommandFailure> {
        self.await_reply(place, uncertain, false, wait, |id| {
            let mut wire = self.inner.wire.lock().unwrap_or_else(|p| p.into_inner());
            let frame = ipc::named::NamedEnvelope::new(
                wire.codec.protocol(),
                id,
                self.inner.proof.clone(),
                O::CAPABILITY,
                operation,
            )
            .map_err(|error| error.to_string())?;
            wire.write_frame(&frame.wire())
                .map_err(|error| error.to_string())
        })
    }

    /// Whether [`Self::stop_task`] can stop one task this chat's agent left
    /// running, as far as [`Self::ask_stops_tasks`] has heard.
    pub fn stops_tasks(&self) -> bool {
        self.inner.stops_tasks.get() == Some(&true)
    }

    /// Whether the daemon has yet to say so, and can. Says it once for each
    /// question, so whoever hears it asks.
    pub fn should_ask_stops_tasks(&self) -> bool {
        self.inner.can_stop_tasks
            && self.inner.stops_tasks.get().is_none()
            && !self.inner.asked_stops_tasks.swap(true, Ordering::AcqRel)
    }

    /// Asks the daemon whether one task can be stopped here. Call off the UI
    /// thread.
    pub fn ask_stops_tasks(&self) {
        let question = ipc::named::ChatTaskStop {
            chat: self.inner.id,
            item: None,
        };
        match self.await_named(None, false, question) {
            Ok(Answer::StopsTasks(able)) => {
                let _ = self.inner.stops_tasks.set(able);
            }
            // The next change to what runs asks again.
            _ => self.inner.asked_stops_tasks.store(false, Ordering::Release),
        }
    }

    /// Stops the one task the snapshot's `left_running` lists as `item`.
    /// Call off the UI thread.
    pub fn stop_task(&self, item: String) -> super::TaskStop {
        let stop = ipc::named::ChatTaskStop {
            chat: self.inner.id,
            item: Some(item),
        };
        match self.await_named(None, true, stop) {
            Ok(Answer::Task(outcome)) => outcome,
            Err(error)
                if error.failure.message != super::failure::delivery::LOST_DELIVERY_OUTCOME =>
            {
                super::TaskStop::Refused(error.failure.message)
            }
            _ => super::TaskStop::Unanswered,
        }
    }

    /// Whether [`Self::resumes_after_stop`] can be asked here.
    pub fn tells_resumes_after_stop(&self) -> bool {
        self.inner.can_tell_resumes
    }

    /// Whether this chat's provider, which stopped by itself, can start again
    /// where it stopped, or `None` when nothing says. Call off the UI thread:
    /// the daemon first waits for proof that the provider is gone.
    pub fn resumes_after_stop(&self) -> Option<bool> {
        if !self.inner.can_tell_resumes {
            return None;
        }
        let question = ipc::named::ChatResumesAfterStop {
            chat: self.inner.id,
        };
        match self.await_named(None, false, question) {
            Ok(Answer::ResumesAfterStop(resumes)) => Some(resumes),
            _ => None,
        }
    }

    /// Whether [`Self::branch_before`] may start a conversation from before a
    /// message of this chat: the daemon can, and hasn't answered
    /// [`Self::ask_branches_before`] that this chat's agent can't.
    pub fn branches_before(&self) -> bool {
        let known = self.inner.branches_before.get().copied();
        known.unwrap_or(self.inner.can_branch_before)
    }

    /// Whether the daemon has yet to say so, and can. Says it once for each
    /// question, so whoever hears it asks.
    pub fn should_ask_branches_before(&self) -> bool {
        self.inner.can_branch_before
            && self.inner.branches_before.get().is_none()
            && !self
                .inner
                .asked_branches_before
                .swap(true, Ordering::AcqRel)
    }

    /// Asks the daemon whether that can be done here. Call off the UI thread.
    pub fn ask_branches_before(&self) {
        let question = ipc::named::ChatBranchBefore {
            chat: self.inner.id,
            ask: ipc::named::BranchAsk::Able,
        };
        match self.await_named(None, false, question) {
            Ok(Answer::BranchesBefore(able)) => {
                let _ = self.inner.branches_before.set(able);
            }
            // The next change to the chat asks again.
            _ => self
                .inner
                .asked_branches_before
                .store(false, Ordering::Release),
        }
    }

    /// Starts a conversation called `name` that holds what came before the
    /// reader's message `item`. Call off the UI thread: it can take a minute.
    pub fn branch_before(&self, item: String, name: String) -> super::BranchedBefore {
        let place = ipc::named::BranchPlace { item, name };
        self.ask_branch(ipc::named::BranchAsk::Before(place))
    }

    /// As [`Self::branch_before`], for the message that began the
    /// conversation: the answer is the permission mode a new one that takes it
    /// is to have.
    pub fn branch_first(&self) -> super::BranchedBefore {
        self.ask_branch(ipc::named::BranchAsk::First)
    }

    fn ask_branch(&self, ask: ipc::named::BranchAsk) -> super::BranchedBefore {
        use super::BranchedBefore;
        if !self.inner.can_branch_before {
            return BranchedBefore::Refused(super::BRANCHES_ELSEWHERE.into());
        }
        let request = ipc::named::ChatBranchBefore {
            chat: self.inner.id,
            ask,
        };
        match self.await_named_within(BRANCH_WAIT, None, true, request) {
            Ok(Answer::Branched(outcome)) => outcome,
            Err(error)
                if error.failure.message != super::failure::delivery::LOST_DELIVERY_OUTCOME =>
            {
                BranchedBefore::Refused(error.failure.message)
            }
            _ => BranchedBefore::Unanswered,
        }
    }

    /// Lets a fixture's chat start others from before its messages.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn fixture_branches_before(&self) {
        let _ = self.inner.branches_before.set(true);
    }

    /// Lets a fixture's chat stop one task.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn fixture_stops_tasks(&self) {
        let _ = self.inner.stops_tasks.set(true);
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

    /// Bring the kept body of a hidden chat up to date once, for when it is
    /// shown. Only growth wakes the surface to recheck its budget. Nothing
    /// happens for a chat that is followed already, keeps no body, or keeps one
    /// from since its agent last reported what it does.
    /// Tells the stream which subagent the reader is currently viewing so
    /// deferred transcripts are fetched on demand and streamed only while
    /// focused.
    pub fn focus_subagent(&self, subagent: Option<String>) -> Result<(), String> {
        self.inner.reads.set_focused_subagent(subagent.clone());
        if !self.inner.reads.can_read_lean || !self.inner.alive.load(Ordering::Acquire) {
            return Ok(());
        }
        let Some(subagent_id) = subagent else {
            return Ok(());
        };
        let needs_fetch = {
            let current = self.inner.publication.current.load();
            current.snapshot.subagents.iter().any(|agent| {
                agent.id == subagent_id
                    && agent.items.is_empty()
                    && (current.snapshot.subagent_has_items(agent) || agent.is_live())
            })
        };
        if needs_fetch && self.inner.visible.load(Ordering::Acquire) {
            self.inner.reads.mark_due();
            self.inner.reads.send_due(
                &self.inner.wire,
                &self.inner.proof,
                &self.inner.next,
                self.inner.id,
            )?;
        }
        Ok(())
    }

    pub fn read_ahead(&self) -> Result<(), String> {
        if self.inner.visible.load(Ordering::Acquire)
            || !self.inner.body_requested.load(Ordering::Acquire)
            || self.keeps_last_report()
        {
            return Ok(());
        }
        self.inner.reads.ask_ahead();
        self.inner
            .presence
            .visibility
            .store(true, Ordering::Release);
        self.notify_presence()
    }

    fn keeps_last_report(&self) -> bool {
        let reported = self
            .inner
            .activity
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .generation;
        let held = self.inner.publication.current.load();
        held.resident && held.snapshot.generation >= reported
    }

    /// Keep control notifications flowing for queued commands while
    /// `interested`, and the messages last read while `retain_body`, which a
    /// chat out of sight may do without.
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
        // One attached out of sight was never followed either.
        if !interested {
            self.inner.reads.fall_behind();
        }
        if interested || !retain_body {
            self.inner.reads.cancel_ahead();
        }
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
    /// The person wrote a message for the chat that this window now holds.
    /// The daemon hears of it even where one was held already. Call it before
    /// [`Self::set_holds_followups`].
    pub fn note_written(&self) -> Result<(), String> {
        self.inner.presence.wrote.store(true, Ordering::Release);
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
/// Each terminal comes with the live proof saved for it, if it has one.
/// Results correspond to the input order. A rejected terminal does not block
/// other receipts, and a missing daemon has no in-memory receipts to retire.
pub fn acknowledge_terminal_handoffs(
    terminals: &[(TerminalId, Option<HostSessionProof>)],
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
    terminals: &[(TerminalId, Option<HostSessionProof>)],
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
        .map(|(terminal, host)| {
            // Exited descriptors have no live proof; their saved UUID retires only
            // a matching receipt and never authorizes execution.
            if let Some(expected) = host {
                if !expected.is_complete() {
                    return Err(
                        "Terminal handoff acknowledgement has an incomplete daemon proof".into(),
                    );
                }
                // A different, proven daemon never held this in-memory receipt.
                if expected != client.proof() {
                    return Ok(());
                }
            }
            if let Some(error) = &connection_failure {
                return Err(error.clone());
            }
            match client.commit_terminal_handoff(*terminal) {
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

    /// Restores through a peer that stays open and hands `seen` each
    /// visibility and follow-up hold it is told.
    pub fn restore_watched(
        session: Session,
        resolved: Session,
        seen: std::sync::mpsc::Sender<ClientRequest>,
        answer: impl FnOnce(ClientRequest) -> ServerMessage + Send + 'static,
    ) -> Result<ClientHandle, StartFailure> {
        restore_through(session, Some(resolved), true, answer, move |request| {
            let _ = seen.send(request.clone());
        })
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
        restore_through(session, resolved, stay_open, answer, |_| {})
    }

    fn restore_through(
        session: Session,
        resolved: Option<Session>,
        stay_open: bool,
        answer: impl FnOnce(ClientRequest) -> ServerMessage + Send + 'static,
        admitted: impl Fn(&ClientRequest) + Send + 'static,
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
                admitted(&request.request);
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
