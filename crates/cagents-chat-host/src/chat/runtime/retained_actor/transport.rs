//! Authenticated retained Claude helper and bounded attachment transport.
use super::super::{
    IDLE_CLOSE_CHANGED, IdleClose, LocalHandle, QueueRefusal, Rejection, RetainedObserver, Update,
};
pub use super::final_snapshot::{RetirementInspection, VerifiedRetirement};
use super::journal::Journal;
use super::journal::{ContinuityLoss, InputIdentity, InputReceipt, InputState, OutboxEntry};
use super::{MAX_FRAME, deadline_io, final_snapshot, journal};
use crate::{
    agent_execution::mailbox::{Recognizer, RetainedRecognition, Seal},
    chat::{
        self, Command, Snapshot,
        protocol::{ExecutionContext, ProcessSpec, TransportSpec},
    },
    daemon::{
        child_events::ChildEvents,
        holder_registry::{self as registry, Kind, Process, Record},
        owned_children::DetachedWork,
    },
    model::HostSessionProof,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs::File,
    os::{
        fd::{AsRawFd, FromRawFd, RawFd},
        unix::{
            fs::MetadataExt,
            net::{UnixListener, UnixStream},
            process::CommandExt,
        },
    },
    path::PathBuf,
    process::{Command as ChildCommand, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
#[cfg(all(target_os = "linux", any(test, feature = "test-support")))]
#[path = "startup_observation.rs"]
pub mod startup_observation;

const ARGUMENT: &str = "--cagents-native-actor";
pub(super) const PROTOCOL: u32 = 2;
const CAPABILITY: &str = registry::RETAINED_CLAUDE_CAPABILITY;
const STARTUP_EXIT_CAPABILITY: &str = "retained-actor-startup-exit";
#[cfg(target_os = "macos")]
const SCOPED_CLOSE: &str = "retained-close-scope-1";
const PROVIDER_RETIREMENT: &str = "retained-provider-retirement-1";
const TIMEOUT: Duration = Duration::from_secs(5);
/// Explicit close waits for the provider to acknowledge interruption and exit,
/// then allows time for the helper to reap orphans and publish the final state.
const CLOSE_TIMEOUT: Duration = chat::INTERRUPT_TIMEOUT
    .saturating_add(chat::TERMINATE_GRACE)
    .saturating_add(Duration::from_secs(8));
/// How often the serve loop checks admitted inputs for completion.
const INPUT_COMPLETION_POLL: Duration = Duration::from_millis(20);
/// How long a caller waits for an input's acknowledgement before reporting
/// its outcome as unknown.
const ACKNOWLEDGEMENT_WAIT: Duration = Duration::from_secs(10);
/// Delay before the second retransmission of an input whose `input` call
/// failed. Later delays double, up to `TIMEOUT`.
const RETRANSMIT_DELAY: Duration = Duration::from_millis(100);
/// How long before its caller stops waiting an unconfirmed input is settled,
/// so a caller still waiting hears the outcome.
const SETTLE_MARGIN: Duration = Duration::from_secs(1);
/// How many times the helper may refuse to settle an unconfirmed input for
/// now, as a busy or full journal does, before new input stops waiting on it.
/// Retries back off to `TIMEOUT`, so this spans up to about a minute. The
/// helper is still asked afterwards, every `OVERDUE_RETRY`, since nothing
/// later reaches it in order until it settles the input. A refusal its
/// journal gives for good ends the asking at once.
const SETTLE_ATTEMPTS: u32 = 12;
/// How long new input waits on a helper that does not answer requests to
/// settle an unconfirmed input. Missed answers are not counted toward
/// `SETTLE_ATTEMPTS`, as the helper may return and settle it, but a helper
/// that is alive and never answers in time, such as one wedged on its
/// journal, would otherwise fence input for good. After this, new input is
/// refused at once while the helper is still asked, backing off to
/// `OVERDUE_RETRY` between requests.
const SETTLE_LIMIT: Duration = Duration::from_secs(120);
/// The longest wait between requests to settle an input once new input no
/// longer waits for it. Each request can occupy the helper, and this pump, for up to
/// `TIMEOUT`, so a slow helper is not kept from serving state meanwhile.
const OVERDUE_RETRY: Duration = Duration::from_secs(60);
/// How long a transcript or changed-files read may take, including retries.
/// The requesting connection waits outside the daemon's control gate.
/// A timed-out transcript read schedules another attempt (see [`PRESENTATION_RETRY`]).
const READ_WAIT: Duration = TIMEOUT;
/// How long the helper may go without answering for its state before the
/// reader is asked to read, so a reader showing what the helper last
/// published learns that it no longer answers.
const STATE_SILENCE: Duration = Duration::from_secs(10);
/// How long after a read failed while the helper was alive the reader is
/// asked to read again, so a failure clears once the helper answers.
const PRESENTATION_RETRY: Duration = Duration::from_secs(3);
// These reach the person through the chat pane, attached to a message, a
// model choice or a stop. They say what happened to it and what to do; the
// helper's own reasons stay in the logs.
use crate::chat::failure::delivery::{
    CLOSING_INPUT, CROWDED_INPUT, DAMAGED_INPUT, DISCONTINUOUS_INPUT, HANDOVER_INPUT,
    OVERSIZED_INPUT, RECONNECTING_INPUT, RETIRING_INPUT, STOPPED_INPUT, UNACKNOWLEDGED_ANSWER,
    UNACKNOWLEDGED_INPUT, UNACKNOWLEDGED_STOP, UNAVAILABLE_INPUT, UNCONFIRMED_INPUT,
    UNRESOLVABLE_INPUT, UNSETTLEABLE_INPUT, UNSETTLED_INPUT, UNSUPPORTED_INPUT,
};
/// The outcome of an admitted input the actor's queue would not take.
fn unrun_input_outcome(refusal: QueueRefusal) -> &'static str {
    match refusal {
        QueueRefusal::Closed => CLOSING_INPUT,
        QueueRefusal::Full => CROWDED_INPUT,
    }
}
/// A helper's answer to a request it does not implement, such as an older
/// helper asked to settle an input.
const UNKNOWN_METHOD: &str = "Unknown retained actor method/version";
fn courier_entry(steer: bool) -> super::super::CourierEntry {
    if steer {
        super::super::CourierEntry::Steer
    } else {
        super::super::CourierEntry::Prompt
    }
}
pub(super) fn payload_digest(bytes: &[u8]) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    Sha256::digest(bytes).into()
}

#[derive(Serialize, Deserialize)]
enum InputPayload {
    /// `steer` asks the courier's prompt into the running turn instead; a
    /// helper that does not publish [`Resident::steers_courier`] is never
    /// asked, and omitting it keeps the frame an older helper reads.
    IdlePrompt {
        text: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        steer: bool,
    },
    IdleCompact,
    TrackedCompact(uuid::Uuid),
    Command {
        run: Option<crate::model::RunId>,
        command: Command,
        decline_only: bool,
    },
    Mailbox {
        run: Option<crate::model::RunId>,
        text: String,
        // Older resident helpers still use this to verify their live echo.
        evidence: crate::agent_execution::mailbox::FrameEvidence,
        /// As for [`InputPayload::IdlePrompt`]; never with a run.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        steer: bool,
    },
    Interrupt {
        run: Option<crate::model::RunId>,
        including_subagents: bool,
    },
    /// An answer given in the person's place. A helper that predates it
    /// refuses it as unsupported, which leaves the request for the person.
    Reviewed(Box<chat::ReviewedAnswer>),
    /// The person's answer from outside the conversation. A helper that
    /// predates it refuses it as unsupported, which leaves the request
    /// for them to answer in the conversation.
    Pending(Box<chat::PendingAnswer>),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActorIdentity {
    pub instance: uuid::Uuid,
    pub record: Record,
}
/// Immutable retirement evidence, never current account read/delete authority.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RetirementReceipt {
    /// Legacy private receipts always projected installed capability.
    #[serde(default = "legacy_installed", skip_serializing_if = "is_installed")]
    pub installed: bool,
    pub identity: ActorIdentity,
    pub proof: HostSessionProof,
    pub source: chat::Session,
    pub previous_sources: Vec<chat::Session>,
    pub launch_account_scope: Result<crate::account::scope::LaunchAccountScope, String>,
    pub confirmed_session: Option<String>,
    pub paired_holder: Option<crate::terminal::holder::Record>,
    #[cfg(target_os = "macos")]
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub detached_cleanup_proved: bool,
}
pub(super) fn legacy_installed() -> bool {
    true
}
pub(super) fn is_installed(value: &bool) -> bool {
    *value
}

#[derive(Clone, Serialize, Deserialize)]
pub struct CloseObservation {
    pub actor_id: uuid::Uuid,
    pub turn_generation: u64,
    pub activity: crate::agent::ActivityState,
    pub ready: bool,
    pub exited: bool,
    pub completed: bool,
    pub closing: bool,
    pub owns_work: bool,
}
#[derive(Clone, Serialize, Deserialize)]
pub struct Resident {
    pub provider_process: Option<Process>,
    pub generation: u64,
    pub session_id: Option<String>,
    pub title: Option<String>,
    #[serde(default)]
    pub opening_title: Option<chat::OpeningTitle>,
    pub ready: bool,
    pub busy: bool,
    pub waiting: bool,
    pub working: bool,
    pub activity: crate::agent::ActivityState,

    pub usage: chat::Usage,
    pub native_continuity: chat::NativeContinuity,
    pub requests: Vec<chat::Request>,
    /// How the provider reads each pending request; see
    /// [`chat::Snapshot::request_readings`]. A helper that predates it
    /// reports none, so its requests offer nothing in one tap.
    #[serde(default)]
    pub request_readings: BTreeMap<String, chat::RequestReading>,
    pub notification_content: Vec<(crate::notifications::Kind, crate::notifications::Content)>,
    prompt_revision: u64,
    pub completed: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub provider_parked: bool,
    pub owns_work: bool,
    pub installed: bool,
    pub close: CloseObservation,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    attention_turn: Option<(u64, u64)>,
    pub idle: bool,
    /// Whether the provider holds messages the person queued, which go
    /// before the courier's. A helper that predates it reports none.
    #[serde(default)]
    pub queued_input: bool,
    /// Whether the courier may steer messages into the running turn; see
    /// [`Handle::courier_entry`](super::super::Handle::courier_entry). A
    /// helper that predates it reports false, so it is never asked to.
    #[serde(default)]
    pub steers_courier: bool,
    /// Absent on helpers without the idle-checked compaction command.
    #[serde(default)]
    pub compact: Option<bool>,
    pub failure: Option<String>,
    /// When the latest turn finished, in Unix milliseconds. A helper that
    /// predates it reports none.
    #[serde(default)]
    pub finished_at: Option<u64>,
    pub confirmed_session: Option<String>,
    pub background_subagents: Vec<String>,
    pub interrupt_subagents: Vec<String>,
    /// See [`chat::Snapshot::background_tasks`]. A helper that predates it
    /// reports none.
    #[serde(default)]
    pub background_tasks: Option<usize>,
    /// Until when what the provider scheduled may still start a turn; see
    /// [`chat::Schedule::pending_until`]. A helper that predates it reports
    /// none, as does one with nothing scheduled.
    #[serde(default)]
    pub schedule_pending_until: Option<u64>,
    /// What the provider will run by itself, as its outline (see
    /// [`chat::Schedule::outline`]), which every subscriber is told of. A
    /// helper that predates it reports nothing scheduled.
    #[serde(default)]
    pub schedule: chat::Schedule,
    /// Whether cagents keeps the conversation's schedule; see
    /// [`chat::Capabilities::stops_schedule`]. A helper that predates it
    /// reports false, and is sent no schedule.
    #[serde(default)]
    pub stops_schedule: bool,
    /// What holds the conversation, by name. A helper that predates it
    /// reports none; see [`Resident::work_hold`].
    #[serde(default)]
    work_hold: Option<chat::WorkHold>,
    pub account_reports: Vec<Update>,
    /// The latest answers to side questions, which a poll hands on once.
    /// A helper that predates them reports none.
    #[serde(default)]
    pub side_answers: Vec<chat::SideAnswer>,
    /// How the provider addresses the conversation's subagents. A helper
    /// that predates them reports none.
    #[serde(default)]
    pub agent_addresses: Vec<chat::AgentAddress>,
    #[serde(default)]
    pub active_model: Option<chat::ActiveModel>,
    #[serde(default)]
    pub active_model_revision: u64,
    /// The conversation's prompt cache activity. A helper that predates it
    /// reports none.
    #[serde(default)]
    pub prompt_cache: chat::prompt_cache::Activity,
    next_input: u64,
    acknowledged_input_count: usize,
    /// A helper that can retire unknown outcomes also publishes them here.
    #[serde(default)]
    terminal_input_count: Option<usize>,
    pub continuity_loss: Option<ContinuityLoss>,
    pub retained_runs: Vec<crate::model::RunId>,
    pub outbox_ack: u64,
    pub outbox_latest: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    waiting_attention: Option<super::journal::WaitingAttention>,
    /// Local compatibility evidence from successive authenticated old-helper
    /// publications. A helper never sets this bit.
    #[serde(skip)]
    legacy_waiting_settled: bool,
    changed: u64,
}
impl Resident {
    fn completed_without_work(&self) -> bool {
        self.completed && !self.owns_work
    }

    fn legacy_activity_is_settled(&self) -> bool {
        use crate::agent::ActivityState;
        self.waiting_attention.is_none()
            && !self.waiting
            && self.requests.is_empty()
            && matches!(self.activity, ActivityState::Idle | ActivityState::Working)
    }

    fn waiting_state_cursor(&self) -> u64 {
        // A conditional request is otherwise suppressed by an old helper
        // whose settled state has not changed since the first observation.
        if self.legacy_activity_is_settled() && !self.legacy_waiting_settled {
            self.changed ^ (1u64 << 63)
        } else {
            self.changed
        }
    }

    fn has_retirable_inputs(&self) -> bool {
        self.terminal_input_count
            .unwrap_or(self.acknowledged_input_count)
            > 0
    }

    /// What holds the conversation. A helper that predates names reports its
    /// background subagents only as running ones it cannot name; it never
    /// reports one waiting.
    pub(crate) fn work_hold(&self) -> chat::WorkHold {
        self.work_hold.clone().unwrap_or_else(|| chat::WorkHold {
            turn: self.busy || self.waiting || !self.requests.is_empty(),
            subagents: self
                .background_subagents
                .iter()
                .map(|_| chat::HeldSubagent {
                    name: String::new(),
                    waiting: false,
                })
                .collect(),
        })
    }
}
#[derive(Clone, Serialize, Deserialize)]
pub struct ActorInspection {
    pub identity: ActorIdentity,
    pub source: chat::Session,
    pub previous_sources: Vec<chat::Session>,
    pub execution_console: Option<crate::model::LaunchRecipe>,
    pub paired_holder: Option<crate::terminal::holder::Record>,
    pub state: Resident,
    pub launch_account_scope: Result<crate::account::scope::LaunchAccountScope, String>,
    pub execution_environment: crate::terminal_ipc::ChatExecutionEnvironment,
    pub recovery_environment: BTreeMap<String, String>,
}
#[derive(Serialize, Deserialize)]
struct ClosePublication {
    snapshot: Snapshot,
    resident: Resident,
    #[cfg(target_os = "macos")]
    #[serde(default)]
    detached_cleanup_proved: bool,
}
/// Additive private operation: older protocol-2 helpers refuse the method.
/// A retryable generation mismatch must never be inferred from an error string.
#[derive(Serialize, Deserialize)]
enum ConditionalClosePublication {
    Changed,
    Closed(Box<ClosePublication>),
}
#[derive(Serialize, Deserialize)]
struct Startup {
    protocol: u32,
    source: chat::Session,
    program: String,
    arguments: Vec<String>,
    prepared_identity: chat::protocol::claude::PreparedIdentity,
    environment: BTreeMap<String, String>,
    working_directory: PathBuf,
    directory_fd: Option<RawFd>,
    directory_identity: Option<crate::agent_execution::DirectoryIdentity>,
    mailbox_recognition: Option<StartupRecognition>,
    #[serde(default)]
    mailbox_batches: usize,
    provider_directory_observed: bool,
    recovery_environment: BTreeMap<String, String>,
}

/// The startup payload can change independently of the resident protocol.
/// Before executable pinning, a running daemon could launch the newly
/// installed helper and send just the key, followed by its receipt batches.
#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum StartupRecognition {
    Scoped {
        receipt_lookup_v2: RetainedRecognition,
    },
    Legacy([u8; 32]),
}

impl StartupRecognition {
    fn into_recognizer(
        self,
        control: &UnixStream,
        legacy_batches: usize,
    ) -> Result<Recognizer, String> {
        match self {
            Self::Scoped { receipt_lookup_v2 } => Ok(receipt_lookup_v2.into_recognizer()),
            Self::Legacy(key) => {
                // The old daemon finishes writing these before reading our
                // reply. Drain them without building an in-memory receipt map.
                let deadline = Instant::now() + Duration::from_secs(30);
                for _ in 0..legacy_batches {
                    deadline_io::receive_bytes_until(control, deadline)?;
                }
                Ok(Seal::new(key).recognizer())
            }
        }
    }
}
#[derive(Serialize, Deserialize)]
struct Invocation {
    proof: HostSessionProof,
    epoch: Option<uuid::Uuid>,
    method: String,
    args: Value,
}
#[derive(Serialize, Deserialize)]
struct Attached {
    protocol: u32,
    close_only: bool,
    identity: ActorIdentity,
    epoch: uuid::Uuid,
    resident: Resident,
    source: chat::Session,
    launch_account_scope: Result<crate::account::scope::LaunchAccountScope, String>,
    execution_environment: crate::terminal_ipc::ChatExecutionEnvironment,
    recovery_environment: BTreeMap<String, String>,
}
#[derive(Clone)]
pub(crate) struct RemoteActor(Arc<Remote>);

pub(in crate::chat::runtime) struct WeakRemote(std::sync::Weak<Remote>);

impl WeakRemote {
    pub(in crate::chat::runtime) fn upgrade(&self) -> Option<RemoteActor> {
        self.0.upgrade().map(RemoteActor)
    }
}
struct Pending {
    identity: InputIdentity,
    payload: Value,
    bytes: usize,
    reply: Option<crossbeam_channel::Sender<Result<(), Rejection>>>,
}
/// The newest input whose delivery is unconfirmed. It fences admission until
/// a helper receipt resolves it.
struct UncertainInput {
    identity: InputIdentity,
    /// When its caller stops waiting and reports the outcome as unknown.
    acknowledgement_deadline: Instant,
    /// Set once the original `input` call has failed.
    retransmit: Option<Retransmit>,
    /// The helper's latest refusal of the input, given without a receipt.
    refusal: Option<String>,
    /// How many requests to settle the input the helper has refused.
    settle_failures: u32,
    /// When the helper was first asked to settle the input.
    settling_since: Option<Instant>,
    /// New input is refused at once rather than waiting for this one: the
    /// helper cannot settle it, or has not answered for `SETTLE_LIMIT`. A
    /// receipt for it still lifts the fence.
    unsettleable: bool,
}
impl UncertainInput {
    /// When the helper is asked to settle the input rather than receive it
    /// again.
    fn settle_at(&self) -> Instant {
        self.acknowledgement_deadline
            .checked_sub(SETTLE_MARGIN)
            .unwrap_or(self.acknowledgement_deadline)
    }
}
struct Retransmit {
    next: Instant,
    delay: Duration,
}
struct Remote {
    close_only: bool,
    source: chat::Session,
    identity: ActorIdentity,
    epoch: uuid::Uuid,
    proof: HostSessionProof,
    socket: PathBuf,
    state: Mutex<Arc<Resident>>,
    publication: Mutex<()>,
    final_snapshot: Mutex<Option<Arc<Snapshot>>>,
    environment: Mutex<crate::terminal_ipc::ChatExecutionEnvironment>,
    launch_account_scope: Result<crate::account::scope::LaunchAccountScope, String>,
    recovery_environment: BTreeMap<String, String>,
    desired_visible: Mutex<Option<bool>>,
    wake: Arc<push::Wake>,
    binary_codec: std::sync::OnceLock<bool>,
    /// Open inline frames for a helper built before their current format.
    frames: std::sync::OnceLock<Arc<crate::agent_execution::mailbox::Recognizer>>,
    receipt_presentation: Mutex<Arc<binary::ReceiptPresentation>>,
    desired_observe: AtomicBool,
    notified_prompt_revision: std::sync::atomic::AtomicU64,
    input_sequence: Mutex<u64>,
    uncertain_input: Mutex<Option<UncertainInput>>,
    /// Signalled when the uncertain input is settled.
    input_settled: std::sync::Condvar,
    pending: Mutex<Vec<Pending>>,
    retiring_inputs: Mutex<Vec<InputIdentity>>,
    recovering_inputs: AtomicBool,
    /// After a lost retirement reply, cached idle metadata cannot authorize
    /// more input until the helper answers a state read past the deadline.
    retirement_unconfirmed: AtomicBool,
    notify: Arc<dyn Fn(Update) + Send + Sync>,
    stop: AtomicBool,
    installed: AtomicBool,
    preserved: AtomicBool,
    /// Whether `close` asks the helper to spare the work the provider
    /// already detached. See [`DetachedWork`].
    spare_detached: AtomicBool,
    worker: Mutex<Option<thread::JoinHandle<()>>>,
    startup: Mutex<Option<StartupConnection>>,
    /// When the reader is next asked to read the conversation again, after a
    /// read failed while the helper was alive.
    reread_at: Mutex<Option<Instant>>,
}
struct StartupOwner {
    control: Mutex<Option<UnixStream>>,
    cancelled: AtomicBool,
    progress: Mutex<StartupProgress>,
    finished: std::sync::Condvar,
    #[cfg(all(target_os = "linux", any(test, feature = "test-support")))]
    observed: Option<startup_observation::Signals>,
}

#[derive(Default)]
struct StartupProgress {
    outcome: chat::protocol::LaunchOutcome,
    ordinary_exit: bool,
    exit: Option<HelperExit>,
    reaped: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum HelperExit {
    PrivateStartup = 73,
    SemanticClosure = 74,
}

impl HelperExit {
    fn from_status(status: std::process::ExitStatus) -> Option<Self> {
        [Self::PrivateStartup, Self::SemanticClosure]
            .into_iter()
            .find(|exit| status.code() == Some(i32::from(*exit as u8)))
    }
}

struct StartupConnection {
    control: Option<UnixStream>,
    owner: Arc<StartupOwner>,
    committing: bool,
}

impl StartupConnection {
    fn release_control(&mut self) {
        if let Some(control) = self.control.take() {
            let _ = control.shutdown(std::net::Shutdown::Both);
        }
    }
}

impl StartupOwner {
    fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        if let Some(control) = self
            .control
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
        {
            let _ = control.shutdown(std::net::Shutdown::Both);
        }
    }
}
struct StartupAttempt {
    owner: Arc<StartupOwner>,
    handed_off: bool,
}
impl Drop for StartupAttempt {
    fn drop(&mut self) {
        if !self.handed_off {
            self.owner.cancel();
        }
    }
}
impl chat::protocol::LaunchCleanup for StartupOwner {
    fn request_startup_cancel(&self) {
        self.cancel();
        self.progress
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .ordinary_exit = true;
        self.finished.notify_all();
    }

    fn startup_cleanup_proof(&self) -> Option<chat::protocol::LaunchOutcome> {
        self.progress
            .try_lock()
            .ok()
            .map(|progress| progress.outcome)
    }

    fn cleanup(&self) -> Result<chat::protocol::LaunchOutcome, String> {
        self.cancel();
        let deadline = Instant::now() + Duration::from_secs(40);
        let mut progress = self.progress.lock().unwrap_or_else(|p| p.into_inner());
        while progress.outcome == chat::protocol::LaunchOutcome::Uncertain {
            if progress.ordinary_exit {
                return Err("Daemon shutdown is waiting for the original retained helper".into());
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err("Retained actor startup cleanup remains unconfirmed; its exact owner is retained".into());
            }
            #[cfg(all(target_os = "linux", any(test, feature = "test-support")))]
            if let Some(observed) = &self.observed {
                let _ = observed.waiting_for_cleanup.try_send(());
            }
            progress = self
                .finished
                .wait_timeout(progress, remaining)
                .unwrap_or_else(|p| p.into_inner())
                .0;
        }
        Ok(progress.outcome)
    }
}
#[cfg(all(test, target_os = "linux"))]
fn fixture_preserve_and_join(actor: &RemoteActor) {
    actor.preserve().unwrap();
    // Model the old daemon's exit before rotating its lease. Preserve stops
    // the observer asynchronously; its last authentication request can still
    // briefly probe the lease after it drops. Join only that fixture observer,
    // retaining the actual helper/provider and the old proxy's epoch checks.
    let worker = actor.0.worker.lock().unwrap().take();
    if let Some(worker) = worker {
        worker.join().expect("preserved fixture observer panicked");
    }
}
#[cfg(any(test, feature = "test-support"))]
pub fn fixture_source() -> chat::Session {
    let id = crate::model::TerminalId::new();
    chat::Session {
        id,
        launch: chat::Launch {
            provider: crate::agent::Provider::Claude,
            recipe: crate::model::LaunchRecipe {
                program: "/bin/cat".into(),
                arguments: Vec::new(),
                working_directory: "/var/tmp".into(),
                environment: BTreeMap::new(),
                unset_environment: Default::default(),
            },
            session_id: None,
            draft_model: None,
        },
        proof: Some(HostSessionProof {
            boot_id: crate::model::BootId::new("fixture-boot"),
            host_session_id: crate::model::HostSessionId::new("fixture"),
            host_incarnation: crate::model::HostIncarnation::new("fixture"),
        }),
        terminal: None,
        owned_codex_listener: None,
        native_continuity: Default::default(),
    }
}
impl RemoteActor {
    pub(in crate::chat::runtime) fn downgrade(&self) -> WeakRemote {
        WeakRemote(Arc::downgrade(&self.0))
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn fixture() -> Self {
        Self::fixture_at(PathBuf::from("/nonexistent/cagents-actor-fixture"))
    }
    #[cfg(any(test, feature = "test-support"))]
    pub(in crate::chat::runtime) fn mailbox_input_fixture() -> Self {
        let mut actor = Self::fixture();
        let remote = Arc::get_mut(&mut actor.0).expect("a new fixture proxy is unshared");
        let mut build = registry::BuildIdentity::current(Kind::Native);
        build
            .capabilities
            .push(crate::agent_execution::mailbox::EVIDENCE_CAPABILITY.into());
        remote.identity.record.build = Some(build);
        actor
    }
    /// A fixture proxy for `source`'s retained actor, held under `scope`, whose
    /// helper socket is `socket`. Its holder record names `source`'s terminal
    /// and boot, so the daemon can register and settle its exact ownership.
    #[cfg(any(test, feature = "test-support"))]
    pub fn scripted_fixture(
        socket: PathBuf,
        source: chat::Session,
        scope: Result<crate::account::scope::LaunchAccountScope, String>,
    ) -> Self {
        let mut actor = Self::fixture_at(socket);
        let remote = Arc::get_mut(&mut actor.0).expect("a new fixture proxy is unshared");
        let proof = source
            .proof
            .clone()
            .expect("a retained source carries its proof");
        remote.identity.record.terminal = source.id;
        remote.identity.record.boot = proof.boot_id.clone();
        remote.proof = proof;
        remote.source = source;
        remote.launch_account_scope = scope;
        actor
    }
    /// A fixture proxy whose helper socket is `socket`. The in-process peer
    /// authenticates, because the fixture names this process as its holder.
    #[cfg(any(test, feature = "test-support"))]
    pub fn fixture_at(socket: PathBuf) -> Self {
        use crate::model::{BootId, HostIncarnation, HostSessionId, TerminalId};
        let process = Process::read(std::process::id() as i32).unwrap();
        let boot = BootId::new("fixture-boot");
        let resident = Resident {
            provider_process: Some(process.clone()),
            generation: 1,
            session_id: None,
            title: None,
            opening_title: None,
            ready: true,
            busy: false,
            waiting: false,
            working: false,
            activity: crate::agent::ActivityState::Idle,

            usage: Default::default(),
            native_continuity: Default::default(),
            requests: Vec::new(),
            request_readings: Default::default(),
            notification_content: Vec::new(),
            prompt_revision: 0,
            completed: false,
            provider_parked: false,
            owns_work: true,
            installed: true,
            close: CloseObservation {
                actor_id: uuid::Uuid::new_v4(),
                turn_generation: 0,
                activity: crate::agent::ActivityState::Idle,
                ready: true,
                exited: false,
                completed: false,
                closing: false,
                owns_work: true,
            },
            attention_turn: None,
            idle: true,
            queued_input: false,
            steers_courier: false,
            compact: Some(false),
            failure: None,
            finished_at: None,
            confirmed_session: None,
            background_subagents: Vec::new(),
            interrupt_subagents: Vec::new(),
            background_tasks: Some(0),
            schedule_pending_until: None,
            schedule: Default::default(),
            stops_schedule: false,
            work_hold: None,
            account_reports: Vec::new(),
            side_answers: Vec::new(),
            agent_addresses: Vec::new(),
            active_model: None,
            active_model_revision: 0,
            prompt_cache: Default::default(),
            next_input: 1,
            acknowledged_input_count: 0,
            terminal_input_count: Some(0),
            continuity_loss: None,
            retained_runs: Vec::new(),
            outbox_ack: 0,
            outbox_latest: 0,
            // A current helper's journal reports its waiting disposition from
            // the start; `None` is only what a helper predating it reports.
            waiting_attention: Some(super::journal::WaitingAttention::Unknown),
            legacy_waiting_settled: false,
            changed: 1,
        };
        Self(Arc::new(Remote {
            close_only: false,
            source: fixture_source(),
            identity: ActorIdentity {
                instance: uuid::Uuid::new_v4(),
                record: Record {
                    version: 4,
                    build: Some(registry::BuildIdentity::current(Kind::Native)),
                    kind: Kind::Native,
                    application: crate::instance::APPLICATION_ID.into(),
                    boot: boot.clone(),
                    terminal: TerminalId::new(),
                    holder: process.clone(),
                    root: process,
                },
            },
            epoch: uuid::Uuid::new_v4(),
            proof: HostSessionProof {
                boot_id: boot,
                host_session_id: HostSessionId::new("fixture"),
                host_incarnation: HostIncarnation::new("fixture"),
            },
            socket,
            state: Mutex::new(Arc::new(resident)),
            publication: Mutex::new(()),
            final_snapshot: Mutex::new(None),
            environment: Mutex::new(crate::terminal_ipc::ChatExecutionEnvironment(
                Default::default(),
            )),
            launch_account_scope: Err("fixture has no account scope".into()),
            recovery_environment: Default::default(),
            desired_visible: Mutex::new(None),
            binary_codec: std::sync::OnceLock::new(),
            frames: std::sync::OnceLock::new(),
            wake: Arc::new(push::Wake::new().unwrap()),
            desired_observe: AtomicBool::new(false),
            notified_prompt_revision: std::sync::atomic::AtomicU64::new(0),
            input_sequence: Mutex::new(1),
            uncertain_input: Mutex::new(None),
            input_settled: std::sync::Condvar::new(),
            pending: Mutex::new(Vec::new()),
            retiring_inputs: Mutex::new(Vec::new()),
            recovering_inputs: AtomicBool::new(false),
            retirement_unconfirmed: AtomicBool::new(false),
            notify: Arc::new(|_| {}),
            stop: AtomicBool::new(false),
            installed: AtomicBool::new(true),
            preserved: AtomicBool::new(false),
            spare_detached: AtomicBool::new(false),

            worker: Mutex::new(None),
            startup: Mutex::new(None),
            reread_at: Mutex::new(None),
            receipt_presentation: Mutex::default(),
        }))
    }
    /// Complete the actual proxy's pending envelope without any external
    /// helper. Tests still use production enqueue, receipt and disconnection
    /// handling; only the authenticated peer's observed outcome is supplied.
    #[cfg(any(test, feature = "test-support"))]
    pub fn settle_input_fixture(&self, outcome: super::super::handle::RetainedInputOutcome) -> u64 {
        use super::super::handle::RetainedInputOutcome;
        let deadline = Instant::now() + Duration::from_secs(3);
        let identity = loop {
            if let Some(identity) = self.pending_inputs().into_iter().next() {
                break identity;
            }
            assert!(
                Instant::now() < deadline,
                "proxy did not admit the fixture input"
            );
            thread::sleep(Duration::from_millis(1));
        };
        match outcome {
            RetainedInputOutcome::Acknowledged(result) => self.apply_receipts(&[InputReceipt {
                identity: identity.clone(),
                state: InputState::Acknowledged(result),
            }]),
            RetainedInputOutcome::Unknown(error) => self.apply_receipts(&[InputReceipt {
                identity: identity.clone(),
                state: InputState::Unknown(error),
            }]),
            RetainedInputOutcome::Unavailable => {
                self.publish_unavailable("Retained actor attachment was superseded");
            }
            RetainedInputOutcome::Disconnected => {
                // Closing the completion channel after admission gives no
                // information about whether the provider consumed the input.
                self.0
                    .pending
                    .lock()
                    .unwrap()
                    .iter_mut()
                    .find(|pending| pending.identity == identity)
                    .unwrap()
                    .reply
                    .take();
            }
        }
        identity.sequence
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(in crate::chat::runtime) fn take_pending_visibility_fixture(&self) -> Option<bool> {
        self.0.desired_visible.lock().unwrap().take()
    }
    #[cfg(any(test, feature = "test-support"))]
    pub fn distinct_attachment_fixture(&self) -> Self {
        let mut other = Self::fixture();
        let remote = Arc::get_mut(&mut other.0).unwrap();
        remote.identity = self.identity();
        remote.proof = self.0.proof.clone();
        remote.source = self.0.source.clone();
        other
    }
    #[cfg(any(test, feature = "test-support"))]
    pub fn publish_session_fixture(&self, session: String) {
        let mut state = self.0.state.lock().unwrap();
        Arc::make_mut(&mut state).session_id = Some(session);
    }
    #[cfg(any(test, feature = "test-support"))]
    pub fn confirm_session_fixture(&self, session: String) {
        let mut state = self.0.state.lock().unwrap();
        Arc::make_mut(&mut state).confirmed_session = Some(session);
    }
    #[cfg(any(test, feature = "test-support"))]
    pub fn completed_failure_fixture() -> Self {
        let actor = Self::fixture();
        {
            let mut state = actor.0.state.lock().unwrap();
            let state = Arc::make_mut(&mut state);
            state.completed = true;
            state.failure = Some("Provider cleanup is unconfirmed".into());
            state.owns_work = true;
        }
        actor
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn completed_waiting_fixture() -> Self {
        let actor = Self::fixture();
        {
            let mut state = actor.0.state.lock().unwrap();
            let state = Arc::make_mut(&mut state);
            state.completed = true;
            state.owns_work = false;
            state.activity = crate::agent::ActivityState::Unknown;
            state.outbox_latest = 1;
        }
        actor
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn open_waiting_fixture() -> Self {
        let actor = Self::fixture();
        {
            let mut state = actor.0.state.lock().unwrap();
            let state = Arc::make_mut(&mut state);
            state.activity = crate::agent::ActivityState::Waiting;
            state.waiting = true;
            state.idle = false;
            state.outbox_latest = 4;
            state.waiting_attention = Some(super::journal::WaitingAttention::Open(3));
        }
        actor
    }

    pub fn waiting_resolution(
        &self,
        through: Option<u64>,
    ) -> Option<crate::chat::runtime::RetainedWaiting> {
        use crate::chat::runtime::RetainedWaiting;

        let state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
        if through.is_some_and(|sequence| sequence > state.outbox_latest) {
            return None;
        }
        if state.completed {
            return Some(if state.owns_work {
                RetainedWaiting::Current
            } else {
                RetainedWaiting::Resolved
            });
        }
        use super::journal::WaitingAttention;
        // Both this disposition and the outbox clock came from the same
        // journal lock. The earlier activity projection may predate them.
        Some(match state.waiting_attention {
            Some(WaitingAttention::Resolved) => RetainedWaiting::Resolved,
            None if state.legacy_waiting_settled => RetainedWaiting::Resolved,
            Some(WaitingAttention::Open(current))
                if through.is_some_and(|sequence| sequence < current) =>
            {
                RetainedWaiting::Superseded
            }
            _ => RetainedWaiting::Current,
        })
    }
    pub fn close_proved(
        identity: &ActorIdentity,
        proof: &HostSessionProof,
        source: &chat::Session,
    ) -> Result<bool, String> {
        authorize_reader(proof)?;
        validate_evidence_record(&identity.record, proof)?;
        final_snapshot::close_proved(identity, proof, source)
    }
    /// Authenticate the new daemon separately from the saved attachment which
    /// committed retirement. The caller must compare the returned tuple with
    /// its durable roster before recording retirement.
    pub fn inspect_retained_retirement(
        record: &Record,
        proof: &HostSessionProof,
    ) -> Result<RetirementInspection, String> {
        authorize_reader(proof)?;
        validate_evidence_record(record, proof)?;
        final_snapshot::inspect_retirement(record, proof)
    }
    /// The exact helper and provider in this record ended without retirement
    /// and left no process in the provider's group or the helper's session.
    /// This proves no writer survives; it is never retirement evidence.
    pub fn inspect_abandoned(record: &Record, proof: &HostSessionProof) -> Result<bool, String> {
        authorize_reader(proof)?;
        validate_evidence_record(record, proof)?;
        super::execution_exit::abandoned(&record.holder, &record.root)
    }
    /// Release the transcript a verified retirement's final receipt no longer
    /// needs. Returns the bytes released; anything not yet retired is kept.
    pub fn compact_retired_receipt(
        record: &Record,
        proof: &HostSessionProof,
    ) -> Result<u64, String> {
        authorize_reader(proof)?;
        validate_evidence_record(record, proof)?;
        final_snapshot::compact_retired(record, proof)
    }
    /// Delete a retired actor's receipts once its census row is collected.
    pub fn remove_retired_receipts(
        record: &Record,
        proof: &HostSessionProof,
    ) -> Result<u64, String> {
        authorize_reader(proof)?;
        validate_evidence_record(record, proof)?;
        final_snapshot::remove_retired(record, proof)
    }
    #[cfg(any(test, feature = "test-support"))]
    pub fn retired_actor_receipt(
        record: &Record,
        proof: &HostSessionProof,
    ) -> Result<Option<RetirementReceipt>, String> {
        authorize_reader(proof)?;
        validate_evidence_record(record, proof)?;
        final_snapshot::retired_actor_receipt(record, proof)
    }
    pub fn is_close_only(&self) -> bool {
        self.0.close_only
    }
    #[cfg(test)]
    pub(crate) fn opens_frames_for_helper(&self) -> bool {
        self.0.frames.get().is_some()
    }
    /// Whether the helper was built before cagents recognized the prompts
    /// it sends, so what it shows still has them as the person's.
    pub(super) fn shows_internal_prompts_as_users(&self) -> bool {
        !has_frame_capability(
            &self.0.identity.record,
            crate::agent_execution::mailbox::INTERNAL_PROMPTS_CAPABILITY,
        )
    }
    pub fn is_record(record: &Record) -> bool {
        record.kind == Kind::Native
            && record.build.as_ref().is_some_and(|build| {
                build
                    .capabilities
                    .iter()
                    .any(|capability| capability == CAPABILITY)
            })
    }
    pub fn wake_outcomes(&self) {
        let state = self.state();
        if state.completed_without_work()
            || state.attention_turn.is_some()
            || state.waiting_attention == Some(super::journal::WaitingAttention::Resolved)
            || state.legacy_activity_is_settled()
            || state.outbox_latest > state.outbox_ack
            || state
                .continuity_loss
                .as_ref()
                .is_some_and(|loss| !loss.acknowledged)
        {
            (self.0.notify)(Update::RetainedOutcomes);
        }
    }
    #[cfg(all(test, target_os = "linux"))]
    pub fn native_holder_record(&self) -> &Record {
        &self.0.identity.record
    }
    #[cfg(test)]
    pub(super) fn proof(&self) -> HostSessionProof {
        self.0.proof.clone()
    }
    pub fn identity(&self) -> ActorIdentity {
        self.0.identity.clone()
    }
    pub fn same_attachment(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
    /// Unlike snapshots, resolution always authenticates this live epoch.
    pub fn resolve_source(&self, source: &chat::Session) -> Result<chat::Session, String> {
        self.resolve_source_until(source, Instant::now() + TIMEOUT)
    }
    fn resolve_source_until(
        &self,
        source: &chat::Session,
        deadline: Instant,
    ) -> Result<chat::Session, String> {
        if self.0.close_only {
            return Err(close_only_refusal());
        }
        let resolved: Result<chat::Session, String> = exchange(
            &self.0.socket,
            &self.0.identity.record,
            &Invocation {
                proof: self.0.proof.clone(),
                epoch: Some(self.0.epoch),
                method: "resolve_source".into(),
                args: json!([source]),
            },
            deadline,
        )?;
        let resolved = resolved?;
        if resolved.id != self.0.identity.record.terminal
            || resolved.proof.as_ref() != Some(&self.0.proof)
            || resolved.launch.provider != crate::agent::Provider::Claude
            || resolved.launch.recipe != self.0.source.launch.recipe
            || resolved.owned_codex_listener.is_some()
            || !matches!(
                resolved.native_continuity,
                chat::NativeContinuity::RetainedClaudeActor { protocol: PROTOCOL }
            )
            || !resolved.has_valid_native_continuity()
        {
            return Err(
                "Retained source resolution changed its exact actor or issued account/recipe"
                    .into(),
            );
        }
        Ok(resolved)
    }
    pub fn owns_work(&self) -> bool {
        !self.0.preserved.load(Ordering::Acquire) && self.state().owns_work
    }
    /// An installed live attachment can account for this exact provider.
    /// An unavailable proxy deliberately retains ownership evidence for cleanup.
    pub(in crate::chat::runtime) fn hosts_live_provider(&self, provider: &Process) -> bool {
        let state = self.state();
        state.provider_process.as_ref() == Some(provider)
            && state.installed
            && state.ready
            && state.owns_work
            && !state.completed
            && !state.close.closing
            && !self.0.close_only
            && !self.0.identity.record.holder.exited()
            && !self.0.stop.load(Ordering::Acquire)
            && !self.0.preserved.load(Ordering::Acquire)
    }
    pub fn exited_recovery_queue(&self) -> Option<Vec<chat::QueuedMessage>> {
        if !self.state().completed {
            return None;
        }
        // The helper serializes a reference under this attachment's proof.
        // The body may be much larger than a presentation RPC can carry.
        match self.call::<Option<[u8; 32]>>("exit_recovery_queue", Value::Null) {
            Ok(Some(digest)) => {
                final_snapshot::read_recovery_queue(&self.0.identity.record, digest).ok()
            }
            Ok(None) | Err(_) => final_snapshot::read_exited_recovery_queue(
                &self.0.identity,
                &self.0.proof,
                &self.0.source,
            )
            .ok()
            .flatten()
            .filter(|messages| messages.iter().all(|message| message.editable)),
        }
    }

    pub fn state(&self) -> Arc<Resident> {
        self.0
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    pub(in crate::chat::runtime) fn retirement_unconfirmed(&self) -> bool {
        self.0.retirement_unconfirmed.load(Ordering::Acquire)
    }

    fn resolve_retirement_observation(&self) {
        if self.0.retirement_unconfirmed.swap(false, Ordering::AcqRel) && self.state().idle {
            (self.0.notify)(Update::PromptAvailable);
        }
    }

    pub(in crate::chat::runtime) fn try_session_id(&self) -> Option<Option<String>> {
        super::super::session_id_if_available(&self.0.state, |state| &state.session_id)
    }

    pub fn attention_turn(&self, sequence: Option<u64>) -> Result<Option<(u64, u64)>, String> {
        let state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
        if sequence.is_some_and(|sequence| sequence > state.outbox_latest) {
            return Err("The latest retained outcome is awaiting its actor publication".into());
        }
        Ok(state.attention_turn)
    }
    pub fn refresh_state(&self) -> Result<(), String> {
        self.refresh_state_until(Instant::now() + TIMEOUT)
    }
    fn refresh_state_until(&self, deadline: Instant) -> Result<(), String> {
        let resolves_retirement = self.retirement_unconfirmed();
        let closed = self
            .0
            .final_snapshot
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_some();
        if self.0.stop.load(Ordering::Acquire) && !closed {
            return Err("This retained actor attachment is unavailable; authenticate a new attachment before refreshing".into());
        }
        let before = self.state();
        // An unchanged revision alone does not take the actor's snapshot
        // lock, which serializes the close decision with this observation.
        let after = if resolves_retirement {
            0
        } else {
            before.waiting_state_cursor()
        };
        if let Some(mut resident) =
            self.call_until::<Option<Resident>>("state", json!([after]), deadline)?
        {
            if self.0.stop.load(Ordering::Acquire) {
                if !closed || !resident.close.completed {
                    return Err(
                        "Closed actor metadata changed provider ownership unexpectedly".into(),
                    );
                }
                resident.completed = true;
                resident.owns_work = false;
                resident.ready = false;
                resident.idle = false;
                resident.busy = false;
                let (changed, generation, outbox) = (
                    resident.changed,
                    resident.generation,
                    resident.outbox_latest,
                );
                let active_model_clock = (resident.close.actor_id, resident.active_model_revision);
                if !self.publish_resident_inner(resident, true, Some(&before)) {
                    // Another refresh, such as the outcome broker's while a
                    // close drains the outbox, can publish a newer closed
                    // reply first. This older one is then only stale.
                    let current = self.state();
                    if !(current.completed
                        && (current.changed > changed
                            || current.generation > generation
                            || current.outbox_latest > outbox
                            || (current.close.actor_id == active_model_clock.0
                                && current.active_model_revision > active_model_clock.1)))
                    {
                        return Err("Closed actor metadata was superseded during refresh".into());
                    }
                }
            } else if !self.publish_resident_inner(resident, false, Some(&before))
                && self.0.stop.load(Ordering::Acquire)
            {
                return Err("Retained actor attachment closed during refresh".into());
            }
        }
        if resolves_retirement {
            self.resolve_retirement_observation();
        }
        Ok(())
    }
    /// The helper's unacknowledged outcome page, then its resident state.
    /// The helper confirms a conversation before it journals the outcomes
    /// that follow, so the identity refreshed after the page is at least as
    /// new as every outcome in it. The daemon requires that identity to be
    /// durable before it settles a run from the page.
    pub fn uncommitted_outcomes(&self) -> Result<Vec<OutboxEntry>, String> {
        let page = self.call("outbox_unacked", Value::Null)?;
        self.refresh_state()?;
        Ok(page)
    }
    /// [`Self::uncommitted_outcomes`], bounded by `deadline`.
    pub fn uncommitted_outcomes_until(
        &self,
        deadline: Instant,
    ) -> Result<Vec<OutboxEntry>, String> {
        let page = self.call_until("outbox_unacked", Value::Null, deadline)?;
        self.refresh_state_until(deadline)?;
        Ok(page)
    }
    pub fn outcome_clock_until(&self, deadline: Instant) -> Result<(u64, u64), String> {
        if self.0.stop.load(Ordering::Acquire) {
            return Err("This retained Answer attachment is no longer authoritative".into());
        }
        // Revision zero predates every helper publication. Consume the fresh
        // authenticated response itself: a concurrent observer can supersede
        // the cached UI projection, but cannot replace this causal watermark.
        let state = self
            .call_until::<Option<Resident>>("state", json!([0]), deadline)?
            .ok_or("The retained helper omitted its Answer semantic watermark")?;
        if state.continuity_loss.is_some() || state.outbox_ack > state.outbox_latest {
            return Err(
                "Retained semantic continuity is unconfirmed; the answer must not be repeated"
                    .into(),
            );
        }
        let clock = (state.outbox_ack, state.outbox_latest);
        self.publish_resident(state);
        if self.0.stop.load(Ordering::Acquire) {
            return Err(
                "The retained Answer attachment changed during semantic synchronization".into(),
            );
        }
        Ok(clock)
    }
    pub fn set_visible(&self, visible: bool) {
        *self
            .0
            .desired_visible
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(visible);
        self.0.wake.notify();
    }
    pub fn observe_next_update(&self) -> u64 {
        self.0.desired_observe.store(true, Ordering::Release);
        self.0.wake.notify();
        self.state().generation
    }
    #[cfg(any(test, feature = "test-support"))]
    pub fn attachment_snapshot(&self) -> Snapshot {
        let state = self.state();
        Snapshot {
            generation: state.generation,
            turn_generation: state.close.turn_generation,
            session_id: state.session_id.clone(),
            title: state.title.clone(),
            ready: state.ready,
            busy: state.busy,
            waiting: state.waiting,
            usage: state.usage.clone(),
            requests: state.requests.clone(),
            request_readings: state.request_readings.clone(),
            native_continuity: state.native_continuity.clone(),
            error: state.failure.clone(),
            exited: state.completed,
            ..Snapshot::default()
        }
    }
    /// Bounded resident projection; never performs socket I/O or reads transcript pages.
    #[cfg(test)]
    pub fn notification_content(
        &self,
        kind: crate::notifications::Kind,
    ) -> crate::notifications::Content {
        self.state()
            .notification_content
            .iter()
            .find(|(candidate, _)| *candidate == kind)
            .map(|(_, content)| content.clone())
            .unwrap_or_default()
    }
    #[cfg(any(test, feature = "test-support"))]
    pub fn conversation_title(
        &self,
    ) -> Result<(Option<String>, Option<String>), super::super::TitleUnavailable> {
        self.conversation_naming()
            .map(|naming| (naming.session, naming.provider))
    }
    pub fn conversation_naming(
        &self,
    ) -> Result<super::super::ConversationNaming, super::super::TitleUnavailable> {
        let state = self.0.state.try_lock().map_err(|error| match error {
            std::sync::TryLockError::WouldBlock => super::super::TitleUnavailable::Busy,
            std::sync::TryLockError::Poisoned(_) => super::super::TitleUnavailable::Poisoned,
        })?;
        Ok(super::super::ConversationNaming {
            session: state.session_id.clone(),
            provider: state.title.clone(),
            provider_cleared: false,
            opening: state.opening_title.clone(),
        })
    }
    pub fn launch_account_scope(&self) -> Result<&crate::account::scope::LaunchAccountScope, &str> {
        self.0.launch_account_scope.as_ref().map_err(String::as_str)
    }
    pub fn execution_environment(&self) -> crate::terminal_ipc::ChatExecutionEnvironment {
        self.0
            .environment
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }
    pub fn recovery_environment(&self) -> BTreeMap<String, String> {
        self.0.recovery_environment.clone()
    }
    #[cfg(any(test, feature = "test-support"))]
    pub fn resource_lifetime(&self) -> Box<dyn Fn() -> bool> {
        let weak = Arc::downgrade(&self.0);
        Box::new(move || weak.upgrade().is_some())
    }
    pub fn spawn(
        mut spec: ProcessSpec,
        source: chat::Session,
        prepared_identity: chat::protocol::claude::PreparedIdentity,
        recovery_environment: BTreeMap<String, String>,
        notify: impl Fn(Update) + Send + Sync + 'static,
    ) -> Result<Self, String> {
        if source.launch.provider != crate::agent::Provider::Claude
            || !matches!(spec.transport, TransportSpec::JsonLines)
        {
            return Err("Retained actors require the Claude stream-json transport".into());
        }
        spec.withhold_environment();
        let proof = source
            .proof
            .clone()
            .ok_or("Retained actor launch lacks daemon ownership proof")?;
        let directory = spec
            .execution
            .as_ref()
            .and_then(|context| context.directory_descriptor());
        let directory_fd = directory.as_ref().map(|file| file.as_raw_fd());
        let observed = spec
            .execution
            .as_ref()
            .map(|context| context.provider_directory_observed(&spec.working_directory))
            .transpose()?
            .unwrap_or(false);
        let request = Startup {
            protocol: PROTOCOL,
            prepared_identity,
            source: source.clone(),
            program: spec.program,
            arguments: spec.arguments,
            environment: spec.environment,
            working_directory: spec.working_directory,
            directory_fd,
            directory_identity: spec
                .execution
                .as_ref()
                .map(|context| context.directory_identity())
                .transpose()?
                .flatten(),
            mailbox_recognition: spec.messages.as_ref().map(|recognizer| {
                StartupRecognition::Scoped {
                    receipt_lookup_v2: recognizer.delegate_to_retained_owner(),
                }
            }),
            mailbox_batches: 0,
            provider_directory_observed: observed,
            recovery_environment,
        };
        let (control, remote) = UnixStream::pair().map_err(|error| error.to_string())?;
        let fd = remote.as_raw_fd();
        let (mut command, _helper_image) = match test_helper_executable()? {
            Some(path) => (ChildCommand::new(path), None),
            None => {
                // Startup is private to this executable. Keep its image
                // through spawn so an installation change cannot mix builds.
                let image = crate::process::own_image().map_err(|error| error.to_string())?;
                (ChildCommand::new(image.path()), Some(image))
            }
        };
        command
            .arg0("cagents-native")
            .arg(ARGUMENT)
            .arg(fd.to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // Exec resets the process-local saved limit. Restore it before the
        // helper starts, so its provider and tools inherit the caller's limit.
        crate::descriptor_limit::inherit(&mut command);
        unsafe {
            command.pre_exec(move || {
                crate::daemon::seal_inherited_descriptors()?;
                if libc::setsid() == -1 || libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                if let Some(directory) = directory_fd
                    && libc::fcntl(directory, libc::F_SETFD, 0) == -1
                {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let owner = Arc::new(StartupOwner {
            control: Mutex::new(Some(
                control.try_clone().map_err(|error| error.to_string())?,
            )),
            cancelled: AtomicBool::new(false),
            progress: Mutex::new(StartupProgress::default()),
            finished: std::sync::Condvar::new(),
            #[cfg(all(target_os = "linux", any(test, feature = "test-support")))]
            observed: startup_observation::matching(&source, spec.execution.as_ref()),
        });
        let mut attempt = StartupAttempt {
            owner: owner.clone(),
            handed_off: false,
        };
        if let Some(context) = &spec.execution {
            context.claim_owner(owner.clone());
        }
        // Allocate the sole child reaper before creating the helper. A startup
        // failure keeps an exact cleanup owner rather than killing an assumed
        // process group or allowing the provider to appear after cancellation.
        let (publish, incoming) = std::sync::mpsc::sync_channel::<std::process::Child>(1);
        let watcher = owner.clone();
        #[cfg(all(target_os = "linux", any(test, feature = "test-support")))]
        let observed = owner
            .observed
            .as_ref()
            .map(|signals| signals.events.clone());
        #[cfg(all(target_os = "linux", any(test, feature = "test-support")))]
        let reaped = observed.clone();
        thread::Builder::new()
            .name("cagents-actor-owner".into())
            .spawn(move || {
                if let Ok(mut child) = incoming.recv() {
                    let status = child.wait();
                    #[cfg(all(target_os = "linux", any(test, feature = "test-support")))]
                    if let Some(observed) = reaped {
                        let waited = status.as_ref().copied().map_err(ToString::to_string);
                        let _ = observed.try_send(startup_observation::Event::Reaped(waited));
                    }
                    if let Ok(status) = status {
                        let mut progress =
                            watcher.progress.lock().unwrap_or_else(|p| p.into_inner());
                        progress.reaped = true;
                        progress.exit = HelperExit::from_status(status);
                        if progress.exit.is_some() {
                            progress.outcome = chat::protocol::LaunchOutcome::TeardownProved;
                        }
                        drop(progress);
                        crate::daemon::wake();
                    }
                    watcher.finished.notify_all();
                }
            })
            .map_err(|error| error.to_string())?;
        {
            {
                let mut progress = owner.progress.lock().unwrap_or_else(|p| p.into_inner());
                if owner.cancelled.load(Ordering::Acquire) {
                    return Err(
                        "Retained actor launch was cancelled before process creation".into(),
                    );
                }
                progress.outcome = chat::protocol::LaunchOutcome::Uncertain;
            }
            let child = match command.spawn() {
                Ok(child) => child,
                Err(error) => {
                    owner
                        .progress
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .outcome = chat::protocol::LaunchOutcome::NoProvider;
                    owner.finished.notify_all();
                    return Err(error.to_string());
                }
            };
            #[cfg(all(target_os = "linux", any(test, feature = "test-support")))]
            if let Some(observed) = observed {
                let _ = observed.try_send(startup_observation::Event::Spawned(
                    startup_observation::capture(&child),
                ));
            }
            publish
                .send(child)
                .map_err(|_| "Retained actor startup lost its exact child reaper")?;
        }
        drop(remote);
        // Keep this channel through installation. EOF before commit asks the
        // helper to clean its still-private actor and every descendant.
        let timeout = Duration::from_secs(30);
        #[cfg(all(target_os = "linux", any(test, feature = "test-support")))]
        let timeout = owner
            .observed
            .as_ref()
            .and_then(|signals| signals.timeout)
            .unwrap_or(timeout);
        let startup_deadline = Instant::now() + timeout;
        deadline_io::send_until(&control, &request, startup_deadline)?;
        let attached: Result<Attached, String> = receive(&control, timeout)?;
        let attached = attached?;
        let startup = StartupConnection {
            control: Some(control),
            owner: owner.clone(),
            committing: false,
        };
        let handle = Self::from_attached(attached, proof, Some(startup), notify)?;
        let record = handle.identity().record;
        crate::daemon::process_scope::warn_if_shared(
            record.holder.pid as u32,
            record.root.pid as u32,
        );
        owner
            .control
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take();
        if let Some(context) = spec.execution {
            context.claim_owner(Arc::new(handle.clone()));
            if context.startup_cancel_requested() {
                return Err("Retained actor startup was cancelled before installation".into());
            }
        }
        attempt.handed_off = true;
        Ok(handle)
    }
    pub fn inspect(record: &Record, proof: HostSessionProof) -> Result<ActorInspection, String> {
        Self::inspect_until(record, proof, Instant::now() + TIMEOUT)
    }
    pub fn inspect_until(
        record: &Record,
        proof: HostSessionProof,
        deadline: Instant,
    ) -> Result<ActorInspection, String> {
        let socket = registry::socket(&registry::directory(Kind::Native)?, record.terminal);
        Self::inspect_at_until(record, proof, &socket, deadline)
    }
    fn inspect_at_until(
        record: &Record,
        proof: HostSessionProof,
        socket: &std::path::Path,
        deadline: Instant,
    ) -> Result<ActorInspection, String> {
        if Instant::now() >= deadline {
            return Err(crate::chat::failure::actor_transport::INSPECT_DEADLINE.into());
        }
        validate_record(record)?;
        let response: Result<ActorInspection, String> = exchange(
            socket,
            record,
            &Invocation {
                proof,
                epoch: None,
                method: "inspect".into(),
                args: Value::Null,
            },
            deadline,
        )?;
        let response = response?;
        if response.identity.record != *record || response.source.id != record.terminal {
            return Err("Retained actor inspection returned another exact holder identity".into());
        }
        Ok(response)
    }
    pub fn adopt(
        record: &Record,
        source: chat::Session,
        proof: HostSessionProof,
        notify: impl Fn(Update) + Send + Sync + 'static,
    ) -> Result<Self, String> {
        Self::adopt_mode(record, source, proof, false, notify)
    }
    pub fn adopt_for_close(
        record: &Record,
        source: chat::Session,
        proof: HostSessionProof,
        notify: impl Fn(Update) + Send + Sync + 'static,
    ) -> Result<Self, String> {
        Self::adopt_mode(record, source, proof, true, notify)
    }
    fn adopt_mode(
        record: &Record,
        source: chat::Session,
        proof: HostSessionProof,
        close_only: bool,
        notify: impl Fn(Update) + Send + Sync + 'static,
    ) -> Result<Self, String> {
        let socket = registry::socket(&registry::directory(Kind::Native)?, record.terminal);
        Self::adopt_at_until(
            record,
            source,
            proof,
            close_only,
            &socket,
            Instant::now() + TIMEOUT,
            notify,
        )
    }
    fn adopt_at_until(
        record: &Record,
        source: chat::Session,
        proof: HostSessionProof,
        close_only: bool,
        socket: &std::path::Path,
        deadline: Instant,
        notify: impl Fn(Update) + Send + Sync + 'static,
    ) -> Result<Self, String> {
        validate_record(record)?;
        let attached: Result<Attached, String> = exchange(
            socket,
            record,
            &Invocation {
                proof: proof.clone(),
                epoch: None,
                method: if close_only { "attach_close" } else { "attach" }.into(),
                args: json!([source, record]),
            },
            deadline,
        )?;
        let attached = attached?;
        if &attached.identity.record != record || attached.close_only != close_only {
            return Err("Retained actor changed identity during attachment".into());
        }
        Self::from_attached(attached, proof, None, notify)
    }
    fn from_attached(
        attached: Attached,
        proof: HostSessionProof,
        startup: Option<StartupConnection>,
        notify: impl Fn(Update) + Send + Sync + 'static,
    ) -> Result<Self, String> {
        if attached.protocol != PROTOCOL {
            return Err(
                "Retained Claude actor protocol is incompatible; no prompt was replayed".into(),
            );
        }
        validate_record(&attached.identity.record)?;
        let socket = registry::socket(
            &registry::directory(Kind::Native)?,
            attached.identity.record.terminal,
        );
        Self::from_attached_at(attached, proof, startup, socket, notify)
    }
    fn from_attached_at(
        attached: Attached,
        proof: HostSessionProof,
        startup: Option<StartupConnection>,
        socket: PathBuf,
        notify: impl Fn(Update) + Send + Sync + 'static,
    ) -> Result<Self, String> {
        let recovering_inputs = attached.resident.has_retirable_inputs();
        let remote = Self(Arc::new(Remote {
            close_only: attached.close_only,
            source: attached.source,
            identity: attached.identity,
            epoch: attached.epoch,
            proof,
            socket,
            desired_visible: Mutex::new(None),
            binary_codec: std::sync::OnceLock::new(),
            frames: std::sync::OnceLock::new(),
            wake: Arc::new(push::Wake::new()?),
            desired_observe: AtomicBool::new(false),
            notified_prompt_revision: std::sync::atomic::AtomicU64::new(0),
            input_sequence: Mutex::new(attached.resident.next_input),
            uncertain_input: Mutex::new(None),
            input_settled: std::sync::Condvar::new(),
            state: Mutex::new(Arc::new(attached.resident)),
            publication: Mutex::new(()),
            final_snapshot: Mutex::new(None),
            environment: Mutex::new(attached.execution_environment),
            launch_account_scope: attached.launch_account_scope,
            recovery_environment: attached.recovery_environment,
            pending: Mutex::new(Vec::new()),
            retiring_inputs: Mutex::new(Vec::new()),
            recovering_inputs: AtomicBool::new(recovering_inputs),
            retirement_unconfirmed: AtomicBool::new(false),
            notify: Arc::new(notify),
            stop: AtomicBool::new(false),
            installed: AtomicBool::new(false),
            preserved: AtomicBool::new(false),
            spare_detached: AtomicBool::new(false),

            worker: Mutex::new(None),
            startup: Mutex::new(startup),
            reread_at: Mutex::new(None),
            receipt_presentation: Mutex::default(),
        }));
        let watch = remote.watch()?;
        let wake = remote.0.wake.clone();
        let weak = Arc::downgrade(&remote.0);
        let worker = thread::Builder::new()
            .name("cagents-actor-proxy".into())
            .spawn(move || {
                // Since when the helper has not answered for its state, and
                // whether the reader was asked to read in that time.
                let mut unanswered: Option<(Instant, bool)> = None;
                loop {
                    let Some(inner) = weak.upgrade() else {
                        break;
                    };
                    if inner.stop.load(Ordering::Acquire) {
                        break;
                    }
                    let actor = Self(inner);
                    let desired = actor
                        .0
                        .desired_visible
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .take();
                    if let Some(visible) = desired
                        && actor.call::<()>("visible", json!([visible])).is_err()
                    {
                        actor
                            .0
                            .desired_visible
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .get_or_insert(visible);
                    }
                    if actor.0.desired_observe.swap(false, Ordering::AcqRel)
                        && actor.call::<()>("observe", Value::Null).is_err()
                    {
                        actor.0.desired_observe.store(true, Ordering::Release);
                    }
                    let resolves_retirement = actor.retirement_unconfirmed();
                    let old = actor.state();
                    let after = if resolves_retirement {
                        0
                    } else {
                        old.waiting_state_cursor()
                    };
                    #[cfg(debug_assertions)]
                    let held = super::fixture_refusal::hold_read(Instant::now() + TIMEOUT);
                    #[cfg(not(debug_assertions))]
                    let held = Ok(());
                    let response =
                        held.and_then(|()| actor.call::<Option<Resident>>("state", json!([after])));
                    let mut retry_housekeeping = response.is_err();
                    // What the reader shows was published before the helper
                    // went quiet, and may no longer be so: a turn shown
                    // working may have finished. Once the helper has not
                    // answered for `STATE_SILENCE`, the reader is asked to
                    // read, so it learns that the helper is not answering
                    // rather than showing the old state as current; until a
                    // read succeeds it is asked again after each failure.
                    match (&response, &mut unanswered) {
                        (Ok(_), _) => unanswered = None,
                        (Err(_), None) => unanswered = Some((Instant::now(), false)),
                        (Err(_), Some((since, asked))) => {
                            if !*asked && since.elapsed() >= STATE_SILENCE {
                                *asked = true;
                                actor.reread_after(Duration::ZERO);
                            }
                        }
                    }
                    if actor.0.stop.load(Ordering::Acquire) {
                        break;
                    }
                    if let Err(error) = &response
                        && actor.endpoint_failed(error)
                    {
                        actor.publish_unavailable(error);
                        break;
                    }
                    let answered = response.is_ok();
                    if let Ok(Some(state)) = response
                        && !actor.publish_resident_inner(state, false, Some(&old))
                        && actor.0.stop.load(Ordering::Acquire)
                    {
                        break;
                    }
                    if resolves_retirement && answered {
                        actor.resolve_retirement_observation();
                    }
                    retry_housekeeping |= actor.reconcile_terminal_inputs().is_err();
                    let identities: Vec<_> = actor
                        .0
                        .pending
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .iter()
                        .filter(|pending| pending.reply.is_some())
                        .map(|pending| pending.identity.clone())
                        .collect();
                    if !identities.is_empty() {
                        match actor.call::<Vec<InputReceipt>>("input_receipts", json!([identities]))
                        {
                            Ok(receipts) => actor.apply_receipts(&receipts),
                            Err(_) => retry_housekeeping = true,
                        }
                    }
                    actor.resolve_uncertain_input();
                    retry_housekeeping |= actor.flush_input_retirements().is_err();
                    actor.ask_for_due_reread();
                    let retry = if watch.is_none() {
                        Some(Duration::from_millis(50))
                    } else {
                        actor.retry_after(retry_housekeeping)
                    };
                    drop(actor);
                    if let Err(error) = wake.wait(watch.as_ref(), retry) {
                        if let Some(inner) = weak.upgrade() {
                            Self(inner).publish_unavailable(&error);
                        }
                        break;
                    }
                }
            })
            .map_err(|error| error.to_string())?;
        *remote.0.worker.lock().unwrap_or_else(|p| p.into_inner()) = Some(worker);
        Ok(remote)
    }
    fn retry_after(&self, failed: bool) -> Option<Duration> {
        let reread = self
            .0
            .reread_at
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .map(|at| at.saturating_duration_since(Instant::now()));
        match (self.housekeeping_after(failed), reread) {
            (Some(housekeeping), Some(reread)) => Some(housekeeping.min(reread)),
            (housekeeping, reread) => housekeeping.or(reread),
        }
    }
    fn housekeeping_after(&self, failed: bool) -> Option<Duration> {
        // Accepted inputs finish through helper publication. Only work that
        // failed, or has a scheduled retransmission, needs a timer.
        if failed
            || self.0.recovering_inputs.load(Ordering::Acquire)
            || self.state().has_retirable_inputs()
            || self.0.desired_observe.load(Ordering::Acquire)
            || self
                .0
                .desired_visible
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .is_some()
            || !self
                .0
                .retiring_inputs
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .is_empty()
        {
            return Some(Duration::from_millis(50));
        }
        self.0
            .uncertain_input
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .and_then(|input| input.retransmit.as_ref())
            .map(|retry| retry.next.saturating_duration_since(Instant::now()))
    }
    fn watch(&self) -> Result<Option<UnixStream>, String> {
        let deadline = Instant::now() + TIMEOUT;
        let control =
            registry::connect_until(&self.0.socket, deadline).map_err(|e| e.to_string())?;
        verify_peer(&control, &self.0.identity.record)?;
        deadline_io::send_until(
            &control,
            &Invocation {
                proof: self.0.proof.clone(),
                epoch: Some(self.0.epoch),
                method: "watch".into(),
                args: Value::Null,
            },
            deadline,
        )?;
        let (result, mut fds) =
            crate::descriptor_frame::receive_json_with_fds_until::<Result<(), String>>(
                &control,
                deadline,
                MAX_FRAME,
                1,
                crate::descriptor_frame::FrameByteOrder::LittleEndian,
            )?;
        verify_replied_peer(&control, &self.0.identity.record)?;
        match result {
            Err(error) if error == UNKNOWN_METHOD => Ok(None),
            Err(error) => Err(error),
            Ok(()) => {
                if fds.len() != 1 {
                    return Err("Retained watcher did not transfer exactly one descriptor".into());
                }
                let watch = UnixStream::from(fds.remove(0));
                watch.set_nonblocking(true).map_err(|e| e.to_string())?;
                Ok(Some(watch))
            }
        }
    }
    fn publish_resident(&self, resident: Resident) -> bool {
        self.publish_resident_inner(resident, false, None)
    }
    fn publish_resident_inner(
        &self,
        mut resident: Resident,
        allow_closed: bool,
        before_request: Option<&Resident>,
    ) -> bool {
        // Serialize metadata admission and all notifications together. Notify
        // callbacks enqueue host updates; the resident lock is never held
        // while invoking them, so consumers may read the accepted projection.
        let _publication = self.0.publication.lock().unwrap_or_else(|p| p.into_inner());
        let updates = {
            let mut state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
            if (self.0.stop.load(Ordering::Acquire)
                && !(allow_closed
                    && state.completed
                    && resident.completed
                    && resident.close.completed))
                || resident.changed < state.changed
                || resident.generation < state.generation
                || resident.outbox_latest < state.outbox_latest
                // A model update can precede its change callback while both
                // general clocks still match an older in-flight sample.
                || (resident.close.actor_id == state.close.actor_id
                    && resident.active_model_revision < state.active_model_revision)
                // Installation is acknowledged independently of observer
                // revisions. A state RPC issued before commit can arrive
                // after its ACK with equal changed/generation values.
                || (state.installed && !resident.installed)
                || (matches!(state.native_continuity,
                    chat::NativeContinuity::RetainedClaudeActor { protocol: PROTOCOL })
                    && resident.native_continuity != state.native_continuity)
            {
                return false;
            }
            use super::journal::WaitingAttention;
            // The helper advances the outbox to open a new wait. Resolving
            // one needs no outbox entry and may get sampled before the change
            // callback advances the revision. Preserve that resolution when
            // an older reply for the same helper and outbox arrives last.
            if state.waiting_attention == Some(WaitingAttention::Resolved)
                && resident.waiting_attention.is_some()
                && resident.close.actor_id == state.close.actor_id
                && resident.outbox_latest == state.outbox_latest
            {
                resident.waiting_attention = state.waiting_attention;
            }
            // The journal can advance before its change callback publishes a
            // new revision. A late response from the same actor must preserve
            // a confirmed turn already accepted at that revision.
            if resident.close.actor_id == state.close.actor_id {
                resident.attention_turn = resident.attention_turn.max(state.attention_turn);
            }
            // Legacy activity was copied before the outbox lock. Confirm
            // settlement with an RPC started after a settled sample of the
            // same outbox arrived. Equal-clock replies already in flight
            // can both carry activity from before that outbox opened a wait.
            resident.legacy_waiting_settled = resident.legacy_activity_is_settled()
                && state.legacy_activity_is_settled()
                && resident.close.actor_id == state.close.actor_id
                && resident.outbox_latest == state.outbox_latest
                && (state.legacy_waiting_settled
                    || before_request.is_some_and(|before| {
                        before.legacy_activity_is_settled()
                            && resident.close.actor_id == before.close.actor_id
                            && resident.outbox_latest == before.outbox_latest
                    }));
            let mut updates = Vec::new();
            let generation = resident.generation;
            let identity_changed = resident.confirmed_session != state.confirmed_session;
            if resident.session_id != state.session_id
                || resident.title != state.title
                || resident.opening_title != state.opening_title
            {
                updates.push(Update::ConversationNameChanged);
            }
            if resident.changed != state.changed
                || resident.generation != state.generation
                || identity_changed
            {
                updates.push(Update::Observed { generation });
                updates.push(Update::Presentation);
            }
            if resident.activity != state.activity {
                updates.push(Update::Activity {
                    state: resident.activity,
                    generation,
                });
            }
            if resident.schedule != state.schedule {
                updates.push(Update::Schedule {
                    generation,
                    schedule: resident.schedule.clone(),
                });
            }
            if resident.failure != state.failure {
                updates.push(Update::FailureChanged);
            }
            if resident.ready && !state.ready {
                updates.push(Update::Ready);
            }
            if (resident.idle || resident.steers_courier)
                && self
                    .0
                    .notified_prompt_revision
                    .fetch_max(resident.prompt_revision, Ordering::AcqRel)
                    < resident.prompt_revision
            {
                updates.push(Update::PromptAvailable);
            }
            // Conversation identity is durable daemon metadata even when no
            // window subscribes and no semantic outcome accompanies it.
            if identity_changed
                || (resident.completed_without_work() && !state.completed_without_work())
                || resident.attention_turn != state.attention_turn
                || (resident.outbox_latest > resident.outbox_ack
                    && resident.outbox_latest != state.outbox_latest)
                || resident.waiting_attention != state.waiting_attention
                || (resident.legacy_activity_is_settled() && !resident.legacy_waiting_settled)
                || resident.legacy_waiting_settled != state.legacy_waiting_settled
                || (resident.continuity_loss != state.continuity_loss
                    && resident
                        .continuity_loss
                        .as_ref()
                        .is_some_and(|loss| !loss.acknowledged))
            {
                updates.push(Update::RetainedOutcomes);
            }
            updates.extend(
                resident
                    .account_reports
                    .iter()
                    .filter(|report| !state.account_reports.contains(report))
                    .cloned(),
            );
            // A helper retained from an older daemon can still supply an
            // answer larger than the window IPC can carry.
            resident.side_answers = resident
                .side_answers
                .into_iter()
                .map(chat::SideAnswer::bounded)
                .collect();
            updates.extend(
                resident
                    .side_answers
                    .iter()
                    .filter(|answer| {
                        !state
                            .side_answers
                            .iter()
                            .any(|previous| previous.id == answer.id)
                    })
                    .cloned()
                    .map(Update::SideAnswer),
            );
            if resident.agent_addresses != state.agent_addresses {
                updates.push(Update::AgentAddresses(resident.agent_addresses.clone()));
            }
            if resident.active_model_revision != state.active_model_revision {
                updates.push(Update::ActiveModel {
                    revision: resident.active_model_revision,
                    model: resident.active_model.clone(),
                });
            }
            *state = Arc::new(resident);
            updates
        };
        for update in updates {
            (self.0.notify)(update);
        }
        true
    }
    #[cfg(test)]
    fn publish_closed(&self, snapshot: Snapshot) {
        self.publish_closed_inner(snapshot, None);
    }
    fn publish_closed_inner(&self, snapshot: Snapshot, resident: Option<Resident>) {
        let snapshot_parked = snapshot.provider_parked;
        let _publication = self.0.publication.lock().unwrap_or_else(|p| p.into_inner());
        *self
            .0
            .final_snapshot
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(Arc::new(snapshot));
        self.0.stop.store(true, Ordering::Release);
        self.0.wake.notify();
        self.abandon_replies();
        let mut state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
        let settled = state.completed_without_work();
        if let Some(mut resident) = resident {
            // A close response may also have been issued before installation
            // was acknowledged. Keep that actor-scoped fact monotonic while
            // retaining the exact final snapshot/receipt above unchanged.
            if state.installed {
                resident.installed = true;
                resident.native_continuity = state.native_continuity.clone();
            }
            if resident.close.actor_id == state.close.actor_id
                && resident.active_model_revision < state.active_model_revision
            {
                resident.active_model = state.active_model.clone();
                resident.active_model_revision = state.active_model_revision;
            }
            *state = Arc::new(resident);
        }
        let closed = Arc::make_mut(&mut state);
        closed.completed = true;
        closed.owns_work = false;
        closed.idle = false;
        closed.ready = false;
        closed.failure = None;
        closed.close.completed = true;
        closed.close.owns_work = false;
        closed.close.closing = true;
        closed.provider_parked |= snapshot_parked;
        let parked = closed.provider_parked;
        drop(state);
        if !settled {
            (self.0.notify)(Update::RetainedOutcomes);
        }
        if parked {
            (self.0.notify)(Update::Presentation);
        }
    }
    fn endpoint_failed(&self, error: &str) -> bool {
        terminal_endpoint_error(error, self.0.identity.record.holder.is_current())
    }
    fn publish_unavailable(&self, error: &str) {
        let _publication = self.0.publication.lock().unwrap_or_else(|p| p.into_inner());
        let dead = !self.0.identity.record.holder.is_current();
        let reason = if dead {
            "The retained Claude actor exited; exact provider cleanup and unfinished input outcomes are unconfirmed".to_owned()
        } else {
            format!("This retained actor attachment is no longer authoritative: {error}")
        };
        let generation;
        {
            let mut state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
            if self.0.stop.load(Ordering::Acquire) {
                return;
            }
            let state = Arc::make_mut(&mut state);
            state.failure = Some(reason.clone());
            state.ready = false;
            state.idle = false;
            state.busy = false;
            state.waiting = false;
            state.working = false;
            state.activity = crate::agent::ActivityState::Unknown;
            state.owns_work = true;
            generation = state.generation;
        }
        for pending in &mut *self.0.pending.lock().unwrap_or_else(|p| p.into_inner()) {
            if let Some(reply) = pending.reply.take() {
                tracing::warn!(
                    sequence = pending.identity.sequence,
                    %reason,
                    "a retained input's outcome is unknown; it must not be regenerated"
                );
                let _ = reply.send(Err(Rejection::Unacknowledged(STOPPED_INPUT.into())));
            }
        }
        (self.0.notify)(Update::Activity {
            state: crate::agent::ActivityState::Unknown,
            generation,
        });
        (self.0.notify)(Update::Observed { generation });
        (self.0.notify)(Update::Presentation);
        self.0.stop.store(true, Ordering::Release);
        self.0.wake.notify();
    }
    #[cfg(all(test, target_os = "linux"))]
    pub(in crate::chat::runtime) fn pinned_launch_directory(
        &self,
    ) -> Result<(crate::agent_execution::DirectoryIdentity, Arc<File>), String> {
        if self.0.close_only {
            return Err(close_only_refusal());
        }
        let deadline = Instant::now() + TIMEOUT;
        let (response, mut descriptors) = (|| {
            let control = registry::connect_until(&self.0.socket, deadline)
                .map_err(|error| error.to_string())?;
            verify_peer(&control, &self.0.identity.record)?;
            deadline_io::send_until(
                &control,
                &Invocation {
                    proof: self.0.proof.clone(),
                    epoch: Some(self.0.epoch),
                    method: "pinned_directory".into(),
                    args: Value::Null,
                },
                deadline,
            )?;
            let received = crate::descriptor_frame::receive_json_with_fds_until::<
                Result<crate::agent_execution::DirectoryIdentity, String>,
            >(
                &control,
                deadline,
                MAX_FRAME,
                1,
                crate::descriptor_frame::FrameByteOrder::LittleEndian,
            )?;
            verify_replied_peer(&control, &self.0.identity.record)?;
            Ok::<_, String>(received)
        })()
        .map_err(|error| interrupted_request("pinned_directory", error))?;
        match response {
            Err(error) => Err(error),
            Ok(identity) => {
                if descriptors.len() != 1 {
                    return Err(
                        "Retained provider did not transfer exactly one directory descriptor"
                            .into(),
                    );
                }
                let directory = Arc::new(File::from(descriptors.remove(0)));
                crate::chat::protocol::validate_launch_directory(&directory, identity)?;
                Ok((identity, directory))
            }
        }
    }
    pub fn call<T: DeserializeOwned>(&self, method: &str, args: Value) -> Result<T, String> {
        self.call_until(method, args, Instant::now() + TIMEOUT)
    }
    pub(in crate::chat::runtime) fn call_until<T: DeserializeOwned>(
        &self,
        method: &str,
        args: Value,
        deadline: Instant,
    ) -> Result<T, String> {
        self.answer_until(method, args, deadline)?
    }
    fn answer<T: DeserializeOwned>(
        &self,
        method: &str,
        args: Value,
    ) -> Result<Result<T, String>, String> {
        self.answer_until(method, args, Instant::now() + TIMEOUT)
    }
    /// One request, keeping the helper's own refusal apart from a failed
    /// exchange. The outer error means the request may or may not have
    /// reached the helper; the inner one is the helper's answer.
    fn answer_until<T: DeserializeOwned>(
        &self,
        method: &str,
        args: Value,
        deadline: Instant,
    ) -> Result<Result<T, String>, String> {
        if self.0.close_only && !close_only_method(method) {
            return Ok(Err(close_only_refusal()));
        }
        let response: Result<Value, String> = exchange(
            &self.0.socket,
            &self.0.identity.record,
            &Invocation {
                proof: self.0.proof.clone(),
                epoch: Some(self.0.epoch),
                method: method.into(),
                args,
            },
            deadline,
        )?;
        match response {
            Ok(value) => serde_json::from_value(value)
                .map(Ok)
                .map_err(|error| error.to_string()),
            Err(refusal) => Ok(Err(refusal)),
        }
    }
    pub fn enqueue(
        &self,
        run: Option<crate::model::RunId>,
        command: Command,
    ) -> Result<crossbeam_channel::Receiver<Result<(), Rejection>>, String> {
        self.enqueue_payload(InputPayload::Command {
            run,
            command,
            decline_only: false,
        })
    }
    /// Reserve this answer's place without waiting for an unconfirmed input.
    pub(in crate::chat::runtime) fn reserve_reviewed(
        &self,
        review: chat::ReviewedAnswer,
    ) -> Result<impl FnOnce() -> Result<(), Rejection> + use<>, Rejection> {
        if !review.is_consistent() {
            return Err(Rejection::Refused(
                "A reviewed answer must answer its own request".into(),
            ));
        }
        let reserved = self
            .reserve_input(InputPayload::Reviewed(Box::new(review)), Duration::ZERO)
            .map_err(Rejection::Refused)?;
        let actor = self.clone();
        Ok(move || {
            actor
                .send_reserved(reserved)
                .recv_timeout(ACKNOWLEDGEMENT_WAIT)
                .map_err(|_| Rejection::Unacknowledged(UNACKNOWLEDGED_INPUT.into()))?
        })
    }
    /// The actor in the helper checks that the request is still pending.
    pub fn answer_pending(&self, answer: chat::PendingAnswer) -> Result<(), Rejection> {
        if !answer.is_consistent() {
            return Err(Rejection::Refused(
                "An answer must answer its own request".into(),
            ));
        }
        self.enqueue_payload(InputPayload::Pending(Box::new(answer)))
            .map_err(Rejection::Refused)?
            .recv_timeout(ACKNOWLEDGEMENT_WAIT)
            .map_err(|_| Rejection::Unacknowledged(UNACKNOWLEDGED_INPUT.into()))?
    }
    /// Preserve the actor's refusal-only check across the process boundary.
    pub fn decline_answer(&self, command: Command) -> Result<(), String> {
        self.enqueue_payload(InputPayload::Command {
            run: None,
            command,
            decline_only: true,
        })?
        .recv_timeout(ACKNOWLEDGEMENT_WAIT)
        .map_err(|_| UNACKNOWLEDGED_ANSWER.to_owned())?
        .map_err(String::from)
    }
    /// Admit one command input without waiting behind an unconfirmed one.
    #[cfg(test)]
    fn enqueue_now(
        &self,
        command: Command,
    ) -> Result<crossbeam_channel::Receiver<Result<(), Rejection>>, String> {
        self.enqueue_payload_within(
            InputPayload::Command {
                run: None,
                command,
                decline_only: false,
            },
            Duration::ZERO,
        )
    }
    #[cfg(any(test, feature = "test-support"))]
    pub fn pending_inputs(&self) -> Vec<InputIdentity> {
        self.0
            .pending
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .map(|pending| pending.identity.clone())
            .collect()
    }
    fn enqueue_payload(
        &self,
        payload: InputPayload,
    ) -> Result<crossbeam_channel::Receiver<Result<(), Rejection>>, String> {
        self.enqueue_payload_within(payload, ACKNOWLEDGEMENT_WAIT)
    }
    /// Admit one input, waiting up to `settle` for an earlier unconfirmed
    /// input to be settled first.
    fn enqueue_payload_within(
        &self,
        payload: InputPayload,
        settle: Duration,
    ) -> Result<crossbeam_channel::Receiver<Result<(), Rejection>>, String> {
        let reserved = self.reserve_input(payload, settle)?;
        Ok(self.send_reserved(reserved))
    }
    /// Gives one input its place in the helper's order, refusing it if it
    /// cannot have one: from here its outcome is the helper's to give, and
    /// later inputs wait for it.
    fn reserve_input(
        &self,
        payload: InputPayload,
        settle: Duration,
    ) -> Result<ReservedInput, String> {
        if self.0.close_only {
            return Err(close_only_refusal());
        }
        if self.0.stop.load(Ordering::Acquire) {
            return Err(UNAVAILABLE_INPUT.into());
        }
        if self.0.recovering_inputs.load(Ordering::Acquire) {
            return Err(RECONNECTING_INPUT.into());
        }
        #[cfg(debug_assertions)]
        {
            if let Some(delay) = super::fixture_refusal::take_delay() {
                std::thread::sleep(delay);
            }
            if let Some(outcome) = super::fixture_refusal::take() {
                return Err(outcome.into());
            }
        }
        let payload = serde_json::to_value(payload).map_err(|error| error.to_string())?;
        let bytes = serde_json::to_vec(&payload).map_err(|error| error.to_string())?;
        let settle_deadline = Instant::now() + settle;
        let identity;
        let response;
        loop {
            self.await_settled_input(settle_deadline)?;
            let mut pending = self.0.pending.lock().unwrap_or_else(|p| p.into_inner());
            if pending.len() >= 65 {
                return Err(CROWDED_INPUT.into());
            }
            if pending.len().saturating_add(
                self.0
                    .retiring_inputs
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .len(),
            ) >= journal::MAX_INPUTS
            {
                return Err(RETIRING_INPUT.into());
            }
            let mut uncertain = self
                .0
                .uncertain_input
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if uncertain.is_some() {
                // Another caller was admitted first; wait for that input too.
                continue;
            }
            let retained: usize = pending
                .iter()
                .map(|pending| pending.bytes)
                .try_fold(0usize, usize::checked_add)
                .unwrap_or(usize::MAX);
            if retained.saturating_add(bytes.len()) > 64 * 1024 * 1024 {
                return Err(CROWDED_INPUT.into());
            }
            let mut sequence = self
                .0
                .input_sequence
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            identity = InputIdentity {
                sequence: *sequence,
                id: uuid::Uuid::new_v4(),
                hash: payload_digest(&bytes),
            };
            let wire = serde_json::to_vec(&Invocation {
                proof: self.0.proof.clone(),
                epoch: Some(self.0.epoch),
                method: "input".into(),
                args: json!([identity, payload]),
            })
            .map_err(|error| error.to_string())?;
            if wire.len() > MAX_FRAME {
                return Err(OVERSIZED_INPUT.into());
            }
            *sequence = sequence
                .checked_add(1)
                .ok_or("Remote actor input sequence exhausted")?;
            let (reply, receiver) = crossbeam_channel::bounded(1);
            response = receiver;
            *uncertain = Some(UncertainInput {
                identity: identity.clone(),
                acknowledgement_deadline: Instant::now() + ACKNOWLEDGEMENT_WAIT,
                retransmit: None,
                refusal: None,
                settle_failures: 0,
                settling_since: None,
                unsettleable: false,
            });
            pending.push(Pending {
                identity: identity.clone(),
                payload: payload.clone(),
                bytes: bytes.len(),
                reply: Some(reply),
            });
            break;
        }
        self.0.wake.notify();
        Ok(ReservedInput {
            identity,
            payload,
            response,
        })
    }
    /// Sends a reserved input to the helper, which can take up to
    /// [`TIMEOUT`]; the receiver gives its outcome.
    fn send_reserved(
        &self,
        reserved: ReservedInput,
    ) -> crossbeam_channel::Receiver<Result<(), Rejection>> {
        let ReservedInput {
            identity,
            payload,
            response,
        } = reserved;
        // A send that unwinds leaves the input's delivery unknown, as a
        // failed call does: the pump must still settle it, or it fences every
        // later input.
        let mut unwinding = UnwindingSend {
            actor: self,
            identity: Some(identity.clone()),
        };
        #[cfg(test)]
        if PANIC_SEND.take() {
            panic!("fixture: the send of a retained input panics");
        }
        // Preserve the exact identity and envelope before crossing the socket.
        // An ambiguous write keeps the receipt pending and fences new input
        // until the metadata pump observes, retransmits or settles it.
        let refusal = match self.answer::<InputReceipt>("input", json!([identity, payload])) {
            Ok(Ok(receipt)) => {
                // Should applying the receipt unwind before it settles the
                // input, the helper answers its resend with the same receipt.
                self.apply_receipts(&[receipt]);
                unwinding.identity = None;
                return response;
            }
            Ok(Err(refusal)) => {
                tracing::warn!(
                    sequence = identity.sequence,
                    %refusal,
                    "the retained actor refused an input without a receipt"
                );
                Some(refusal)
            }
            Err(error) => {
                tracing::warn!(
                    sequence = identity.sequence,
                    %error,
                    "a retained input call failed; its delivery is unknown"
                );
                None
            }
        };
        unwinding.identity = None;
        self.await_retransmission(&identity, refusal);
        response
    }
    /// Has the pump settle a sent input whose delivery is unknown: ask the
    /// helper again, or take `refusal` for its answer.
    fn await_retransmission(&self, identity: &InputIdentity, refusal: Option<String>) {
        if let Some(uncertain) = self
            .0
            .uncertain_input
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_mut()
            .filter(|uncertain| uncertain.identity == *identity)
        {
            // The caller's wait for the outcome starts now.
            uncertain.acknowledgement_deadline = Instant::now() + ACKNOWLEDGEMENT_WAIT;
            uncertain.retransmit = Some(Retransmit {
                next: Instant::now(),
                delay: RETRANSMIT_DELAY,
            });
            uncertain.refusal = refusal;
        }
        self.0.wake.notify();
    }
    /// Inputs reach the helper one at a time, so a caller who arrives while
    /// an earlier input is unconfirmed waits for it to be settled rather
    /// than being refused for the other input's delay.
    fn await_settled_input(&self, deadline: Instant) -> Result<(), String> {
        let mut uncertain = self
            .0
            .uncertain_input
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let mut waited = false;
        while let Some(outstanding) = &*uncertain {
            if self.0.stop.load(Ordering::Acquire) {
                return Err(UNAVAILABLE_INPUT.into());
            }
            if outstanding.unsettleable {
                // One still being asked about may yet settle; one the proxy
                // stopped asking about never will.
                return Err(if outstanding.retransmit.is_some() {
                    UNSETTLEABLE_INPUT
                } else {
                    UNRESOLVABLE_INPUT
                }
                .into());
            }
            let now = Instant::now();
            if now >= deadline {
                // A caller that does not wait retries on its own schedule.
                if waited {
                    tracing::warn!(
                        sequence = outstanding.identity.sequence,
                        "a retained input is still unconfirmed; the next input was refused"
                    );
                }
                return Err(UNSETTLED_INPUT.into());
            }
            waited = true;
            // Stopping does not signal this condition; recheck it regularly.
            uncertain = self
                .0
                .input_settled
                .wait_timeout(uncertain, (deadline - now).min(RETRANSMIT_DELAY))
                .unwrap_or_else(|p| p.into_inner())
                .0;
        }
        Ok(())
    }
    /// A failed `input` call may never have reached the helper, and a refused
    /// one has no receipt, so no receipt would resolve either fence. While its
    /// caller waits, the exact envelope is retransmitted, backing off while the
    /// helper stays unreachable or refuses it. The helper admits each identity
    /// once and otherwise returns its existing receipt, so this never executes
    /// an input twice.
    ///
    /// Shortly before the caller stops waiting, the helper is asked to settle
    /// the input instead: it returns the receipt of an input it admitted, and
    /// otherwise records the input as refused, so it never starts after its
    /// caller was told its outcome is unknown. Either answer lifts the fence,
    /// and a caller still waiting hears it.
    fn resolve_uncertain_input(&self) {
        let (identity, settle_at, settle, last_refusal) = {
            let mut uncertain = self
                .0
                .uncertain_input
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let Some(uncertain) = uncertain.as_mut() else {
                return;
            };
            let now = Instant::now();
            let settle_at = uncertain.settle_at();
            match &uncertain.retransmit {
                Some(retransmit) if retransmit.next <= now => {}
                _ => return,
            }
            let settle = now >= settle_at;
            if settle {
                uncertain.settling_since.get_or_insert(now);
            }
            (
                uncertain.identity.clone(),
                settle_at,
                settle,
                uncertain.refusal.clone(),
            )
        };
        let answer = if settle {
            self.answer("abandon_input", json!([identity, UNCONFIRMED_INPUT]))
        } else {
            self.answer_input(&identity)
        };
        let refused = matches!(answer, Ok(Err(_)));
        let refusal = match answer {
            Ok(Ok(receipt)) => {
                if settle && matches!(&receipt.state, InputState::Acknowledged(Err(_))) {
                    tracing::warn!(
                        sequence = identity.sequence,
                        refusal = last_refusal.as_deref().unwrap_or("no answer"),
                        "an unconfirmed retained input was settled as not sent"
                    );
                }
                self.apply_receipts(&[receipt]);
                return;
            }
            Ok(Err(refusal)) if settle && refusal == UNKNOWN_METHOD => {
                // An older helper cannot settle it.
                self.stop_settling(&identity, "the retained actor cannot settle inputs");
                return;
            }
            Ok(Err(refusal)) if settle && super::journal::is_final_refusal(&refusal) => {
                // The helper's journal will never settle this input, as one
                // it retired, sealed or sequenced differently: asking again
                // changes nothing.
                tracing::warn!(
                    sequence = identity.sequence,
                    %refusal,
                    "the retained actor refuses to settle an unconfirmed input"
                );
                self.stop_settling(&identity, "the retained actor refuses to settle it");
                return;
            }
            Ok(Err(_)) | Err(_) if settle => {
                // The helper refused to settle it for now, such as on a busy
                // journal, or did not answer; it is asked again after the
                // backoff, for as long as it takes: until it settles the
                // input, nothing later can reach it in order. New input stops
                // waiting on it once the helper has refused `SETTLE_ATTEMPTS`
                // times, or not answered for `SETTLE_LIMIT`, and the helper is
                // then asked only every `OVERDUE_RETRY`.
                let fenced = self
                    .0
                    .uncertain_input
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .as_mut()
                    .filter(|uncertain| uncertain.identity == identity)
                    .is_some_and(|uncertain| {
                        if refused {
                            uncertain.settle_failures += 1;
                        }
                        let fenced = !uncertain.unsettleable
                            && (uncertain.settle_failures >= SETTLE_ATTEMPTS
                                || uncertain
                                    .settling_since
                                    .is_some_and(|since| since.elapsed() >= SETTLE_LIMIT));
                        uncertain.unsettleable |= fenced;
                        fenced
                    });
                if fenced {
                    tracing::warn!(
                        sequence = identity.sequence,
                        refusal = last_refusal.as_deref().unwrap_or("no answer"),
                        "the retained actor has not settled an unconfirmed input in time; new input is refused until it does"
                    );
                    self.0.input_settled.notify_all();
                }
                None
            }
            Ok(Err(refusal)) => Some(refusal),
            Err(_) => None,
        };
        if let Some(UncertainInput {
            identity: current,
            retransmit: Some(retransmit),
            refusal: recorded,
            unsettleable,
            ..
        }) = &mut *self
            .0
            .uncertain_input
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            && *current == identity
        {
            let now = Instant::now();
            retransmit.next = now + retransmit.delay;
            if now < settle_at {
                // Settle on time even while backing off.
                retransmit.next = retransmit.next.min(settle_at);
            }
            let longest = if *unsettleable {
                OVERDUE_RETRY
            } else {
                TIMEOUT
            };
            retransmit.delay = retransmit.delay.saturating_mul(2).min(longest);
            if refusal.is_some() {
                *recorded = refusal;
            }
        }
    }
    /// Stop asking the helper to settle `identity`, which then fences new
    /// input until the helper reports a receipt for it on its own.
    fn stop_settling(&self, identity: &InputIdentity, why: &'static str) {
        tracing::warn!(
            sequence = identity.sequence,
            why,
            "an unconfirmed retained input cannot be settled; new input is refused"
        );
        if let Some(uncertain) = self
            .0
            .uncertain_input
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_mut()
            .filter(|uncertain| &uncertain.identity == identity)
        {
            uncertain.unsettleable = true;
            uncertain.retransmit = None;
        }
        self.0.input_settled.notify_all();
    }
    /// Send the exact original envelope of a pending input again.
    fn answer_input(
        &self,
        identity: &InputIdentity,
    ) -> Result<Result<InputReceipt, String>, String> {
        let payload = self
            .0
            .pending
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .find(|pending| &pending.identity == identity)
            .map(|pending| pending.payload.clone())
            .ok_or("The original input envelope is unavailable; never reconstruct it")?;
        self.answer("input", json!([identity, payload]))
    }
    fn apply_receipts(&self, receipts: &[InputReceipt]) {
        let retire_unknown = self.state().terminal_input_count.is_some();
        let mut pending = self.0.pending.lock().unwrap_or_else(|p| p.into_inner());
        let mut uncertain = self
            .0
            .uncertain_input
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let mut completed = Vec::new();
        pending.retain_mut(|pending| {
            let Some(receipt) = receipts
                .iter()
                .find(|receipt| receipt.identity == pending.identity)
            else {
                return true;
            };
            if uncertain
                .as_ref()
                .is_some_and(|uncertain| uncertain.identity == receipt.identity)
            {
                *uncertain = None;
            }
            let (result, retire) = match &receipt.state {
                InputState::Accepted => return true,
                InputState::Acknowledged(result) => {
                    (result.clone().map_err(Rejection::Refused), true)
                }
                InputState::Unknown(error) => (
                    Err(Rejection::Unacknowledged(error.clone())),
                    retire_unknown,
                ),
            };
            if let Some(reply) = pending.reply.take() {
                let _ = reply.send(result);
            }
            if retire {
                completed.push(pending.identity.clone());
            }
            false
        });
        if uncertain.is_none() {
            self.0.input_settled.notify_all();
        }
        drop(uncertain);
        if completed.is_empty() {
            return;
        }
        let mut retiring = self
            .0
            .retiring_inputs
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        for identity in completed {
            if !retiring.contains(&identity) {
                retiring.push(identity);
            }
        }
        self.0.wake.notify();
    }

    fn reconcile_terminal_inputs(&self) -> Result<(), String> {
        let state = self.state();
        if !state.has_retirable_inputs() && !self.0.recovering_inputs.load(Ordering::Acquire) {
            return Ok(());
        }
        let retire_unknown = state.terminal_input_count.is_some();
        let method = if retire_unknown {
            "terminal_inputs"
        } else {
            "acknowledged_inputs"
        };
        let receipts: Vec<InputReceipt> = self.call(method, Value::Null)?;
        if receipts.len() > 64
            || receipts.iter().any(|receipt| match &receipt.state {
                InputState::Accepted => true,
                InputState::Acknowledged(_) => false,
                InputState::Unknown(_) => !retire_unknown,
            })
        {
            return Err("Helper returned an invalid terminal receipt page".into());
        }
        // Deliver any still-live local waiter before retirement. Older daemon
        // waiters no longer exist; observing their durable terminal outcome
        // settles metadata without reconstructing or replaying their input.
        self.apply_receipts(&receipts);
        let mut retiring = self
            .0
            .retiring_inputs
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        for receipt in &receipts {
            if !retiring.contains(&receipt.identity) {
                retiring.push(receipt.identity.clone());
            }
        }
        if receipts.is_empty() {
            self.0.recovering_inputs.store(false, Ordering::Release);
        }
        Ok(())
    }

    fn flush_input_retirements(&self) -> Result<(), String> {
        let identities: Vec<_> = self
            .0
            .retiring_inputs
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .take(64)
            .cloned()
            .collect();
        if identities.is_empty() {
            return Ok(());
        }
        // No pending/receipt guard is held over the socket. On a lost reply,
        // keep this bounded metadata and repeat only this idempotent ACK.
        self.call::<()>("retire_acknowledged_inputs", json!([identities]))?;
        self.0
            .retiring_inputs
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .retain(|identity| !identities.contains(identity));
        Ok(())
    }

    pub fn submit(
        &self,
        run: Option<crate::model::RunId>,
        command: Command,
    ) -> Result<(), Rejection> {
        let receiver = self.enqueue(run, command).map_err(Rejection::Refused)?;
        receiver
            .recv_timeout(ACKNOWLEDGEMENT_WAIT)
            .map_err(|_| Rejection::Unacknowledged(UNACKNOWLEDGED_INPUT.into()))?
    }
    pub fn deliver<F: FnOnce(bool)>(
        &self,
        deliveries: &super::super::Deliveries,
        chat: crate::model::TerminalId,
        command: Command,
        key: chat::DeliveryKey,
        begin_work: impl FnOnce() -> Result<F, Rejection>,
    ) -> Result<(), Rejection> {
        deliveries.deliver_observed(
            chat,
            key,
            ACKNOWLEDGEMENT_WAIT,
            || Rejection::Unacknowledged(UNACKNOWLEDGED_INPUT.into()),
            || {
                let (reply, settled) = match begin_work() {
                    Ok(settled) => (
                        self.enqueue(None, command).map_err(Rejection::Refused),
                        Some(settled),
                    ),
                    Err(refusal) => (Err(refusal), None),
                };
                (reply, move |accepted| {
                    if let Some(settled) = settled {
                        settled(accepted);
                    }
                })
            },
        )
    }
    /// The courier tries again later on its own, so it does not wait behind
    /// an unconfirmed input; one waiting courier would hold every delivery.
    pub fn try_courier_prompt(
        &self,
        text: String,
        entry: super::super::CourierEntry,
    ) -> Result<(), Rejection> {
        self.try_idle_input(InputPayload::IdlePrompt {
            text,
            steer: entry == super::super::CourierEntry::Steer,
        })
    }
    /// Has the helper admit the courier's prompt, waiting for that at most
    /// `wait`: the call to the helper can take up to [`TIMEOUT`], and the
    /// courier must not hold its caller that long. A prompt still being
    /// admitted then is answered as one admitted is, later.
    pub(in crate::chat::runtime) fn begin_courier_prompt(
        &self,
        text: String,
        entry: super::super::CourierEntry,
        evidence: Option<crate::agent_execution::mailbox::FrameEvidence>,
        wait: Duration,
    ) -> Result<super::super::CourierAnswer, Rejection> {
        let steer = entry == super::super::CourierEntry::Steer;
        let payload = match evidence {
            Some(evidence) => InputPayload::Mailbox {
                run: None,
                text,
                evidence,
                steer,
            },
            None => InputPayload::IdlePrompt { text, steer },
        };
        // Its place in the helper's order is taken here, so no later input
        // overtakes it, and what refuses it at once is answered at once.
        let reserved = self
            .reserve_input(payload, Duration::ZERO)
            .map_err(Rejection::Refused)?;
        let response = reserved.response.clone();
        // Only the call to the helper waits on another thread.
        let (hand, handed) = crossbeam_channel::bounded(1);
        let _ = hand.send(reserved);
        let (sent, sending) = crossbeam_channel::bounded(1);
        let actor = self.clone();
        let take = handed.clone();
        let spawned = thread::Builder::new()
            .name("cagents-courier-admission".into())
            .spawn(move || {
                if let Ok(reserved) = take.recv() {
                    actor.send_reserved(reserved);
                    let _ = sent.send(());
                }
            });
        if let Err(error) = spawned {
            tracing::warn!(%error, "cannot hand a courier prompt to the helper aside; sending it in turn");
            if let Ok(reserved) = handed.try_recv() {
                self.send_reserved(reserved);
            }
            return Ok(super::super::CourierAnswer::pending(response, true));
        }
        // The helper admitted it within the wait, for its actor to give the
        // provider; past the wait, its outcome follows all the same.
        let admitted = sending.recv_timeout(wait).is_ok();
        Ok(super::super::CourierAnswer::pending(response, admitted))
    }
    pub(crate) fn try_idle_compact(&self, request: Option<uuid::Uuid>) -> Result<(), Rejection> {
        if let Some(request) = request {
            match self.try_idle_input(InputPayload::TrackedCompact(request)) {
                Err(Rejection::Refused(reason)) if reason == UNSUPPORTED_INPUT => {}
                result => return result,
            }
        }
        // An older helper explicitly refused the new payload before dispatch.
        self.try_idle_input(InputPayload::IdleCompact)
    }
    pub(crate) fn compaction_outcome(
        &self,
        request: uuid::Uuid,
    ) -> Result<Option<crate::agent_execution::CompactionOutcome>, String> {
        match self.answer("compaction_outcome", json!([request])) {
            Ok(Err(reason)) if reason == UNKNOWN_METHOD => Err(
                "This retained provider was started before compaction outcomes were supported"
                    .into(),
            ),
            Ok(result) => result,
            Err(_) if !self.state().completed => Ok(None),
            Err(reason) => Err(reason),
        }
    }

    fn try_idle_input(&self, payload: InputPayload) -> Result<(), Rejection> {
        let receiver = self
            .enqueue_payload_within(payload, Duration::ZERO)
            .map_err(Rejection::Refused)?;
        receiver
            .recv_timeout(ACKNOWLEDGEMENT_WAIT)
            .map_err(|_| Rejection::Unacknowledged(UNACKNOWLEDGED_INPUT.into()))?
    }
    pub(in crate::chat::runtime) fn accepts_mailbox_evidence(&self) -> bool {
        has_frame_capability(
            &self.0.identity.record,
            crate::agent_execution::mailbox::EVIDENCE_CAPABILITY,
        )
    }

    /// As [`Self::accepts_mailbox_evidence`], for a helper that also opens
    /// the frame an agent's owner sends it.
    pub(in crate::chat::runtime) fn accepts_owner_frames(&self) -> bool {
        self.accepts_mailbox_evidence()
            && has_frame_capability(
                &self.0.identity.record,
                crate::agent_execution::mailbox::OWNER_FRAMES_CAPABILITY,
            )
    }

    pub(in crate::chat::runtime) fn deliver_mailbox(
        &self,
        run: crate::model::RunId,
        text: String,
        evidence: crate::agent_execution::mailbox::FrameEvidence,
    ) -> Result<(), Rejection> {
        let receiver = self
            .enqueue_payload_within(
                InputPayload::Mailbox {
                    run: Some(run),
                    text,
                    evidence,
                    steer: false,
                },
                ACKNOWLEDGEMENT_WAIT,
            )
            .map_err(Rejection::Refused)?;
        receiver
            .recv_timeout(ACKNOWLEDGEMENT_WAIT)
            .map_err(|_| Rejection::Unacknowledged(UNACKNOWLEDGED_INPUT.into()))?
    }

    pub fn interrupt(
        &self,
        run: Option<crate::model::RunId>,
        including_subagents: bool,
    ) -> Result<(), String> {
        let receiver = self.enqueue_payload(InputPayload::Interrupt {
            run,
            including_subagents,
        })?;
        receiver
            .recv_timeout(ACKNOWLEDGEMENT_WAIT)
            .map_err(|_| UNACKNOWLEDGED_STOP.to_owned())?
            .map_err(String::from)
    }

    /// See [`super::super::Handle::show_settled_schedule`]: the exited
    /// helper shows it, or this attachment once the helper has closed.
    pub fn show_settled_schedule(&self, schedule: chat::Schedule) -> bool {
        let state = self.state();
        if !state.completed || !state.stops_schedule {
            return false;
        }
        let generation = {
            let _publication = self.0.publication.lock().unwrap_or_else(|p| p.into_inner());
            let mut closed = self
                .0
                .final_snapshot
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            match closed.as_mut() {
                // A helper that has closed published its last snapshot,
                // which this attachment now keeps.
                Some(snapshot) => {
                    if snapshot.schedule == schedule {
                        return true;
                    }
                    let snapshot = Arc::make_mut(snapshot);
                    snapshot.schedule = schedule.clone();
                    snapshot.generation += 1;
                    let generation = snapshot.generation;
                    let mut state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
                    let state = Arc::make_mut(&mut state);
                    state.schedule_pending_until = schedule.pending_until();
                    state.schedule = schedule.outline();
                    Some((generation, state.schedule.clone()))
                }
                None => None,
            }
        };
        match generation {
            Some((generation, outline)) => {
                (self.0.notify)(Update::Observed { generation });
                (self.0.notify)(Update::Schedule {
                    generation,
                    schedule: outline,
                });
                true
            }
            // Its helper publishes what it shows, as it does the rest. One
            // from before this asks the daemon to try again later.
            None => self
                .call::<bool>("show_schedule", json!([schedule]))
                .unwrap_or(false),
        }
    }

    pub fn snapshot(&self, after: Option<u64>) -> Option<Snapshot> {
        let final_snapshot = self
            .0
            .final_snapshot
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let mut snapshot = match final_snapshot {
            Some(snapshot) => {
                (after != Some(snapshot.generation)).then(|| snapshot.as_ref().clone())
            }
            None => self.call("snapshot", json!([after])).ok().flatten(),
        };
        if let Some(snapshot) = snapshot.as_mut() {
            if snapshot.exited && !snapshot.provider_parked {
                let state = self.state();
                snapshot.provider_parked = state.completed && state.provider_parked;
            }
            if let Some(frames) = self.0.frames.get() {
                frames.recognize_snapshot(snapshot);
            }
            if self.shows_internal_prompts_as_users() {
                crate::agent_execution::mailbox::recognize_internal_prompts(snapshot);
            }
        }
        snapshot
    }
    pub(in crate::chat::runtime) fn open_mailbox_frames(
        &self,
        recognizer: Arc<crate::agent_execution::mailbox::Recognizer>,
    ) {
        // Some already-running helpers advertised seal recognition after
        // receiving a legacy startup without access to recorded receipts.
        if !self.accepts_mailbox_evidence() {
            let _ = self.0.frames.set(recognizer);
        }
    }

    pub fn commit_installation(&self) -> Result<(), String> {
        let continuity = chat::NativeContinuity::RetainedClaudeActor { protocol: PROTOCOL };
        let starting = {
            let mut startup = self.0.startup.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(startup) = startup.as_mut() {
                if startup.owner.cancelled.load(Ordering::Acquire) && !self.state().installed {
                    return Err("Retained actor startup was cancelled before installation".into());
                }
                if startup.committing {
                    return Err("Retained actor installation is still in progress".into());
                }
                startup.committing = startup.control.is_some();
                startup.committing
            } else {
                false
            }
        };
        let result = match self.answer::<()>("commit", Value::Null) {
            Ok(answer) => answer,
            Err(_)
                if starting
                    && self
                        .call::<Option<Resident>>("state", json!([0]))
                        .ok()
                        .flatten()
                        .is_some_and(|state| {
                            state.installed
                                && state.close.actor_id == self.0.identity.instance
                                && state.native_continuity == continuity
                        }) =>
            {
                Ok(())
            }
            Err(error) => Err(error),
        };
        if starting
            && let Some(startup) = self
                .0
                .startup
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .as_mut()
        {
            startup.committing = false;
            if result.is_ok() || startup.owner.cancelled.load(Ordering::Acquire) {
                // The helper checks EOF and installation together before
                // handling queued requests. EOF aborts a still-private actor
                // and leaves a committed actor for exact semantic retirement.
                startup.release_control();
            }
        }
        result?;
        // Use the same publication fence as the observer. No local revision
        // is invented: the next authentic helper publication owns its clocks.
        {
            let _publication = self.0.publication.lock().unwrap_or_else(|p| p.into_inner());
            self.0.installed.store(true, Ordering::Release);
            let mut state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
            let state = Arc::make_mut(&mut state);
            state.installed = true;
            state.native_continuity = continuity;
        }
        Ok(())
    }
    pub fn preserve(&self) -> Result<(), String> {
        self.call::<()>("preserve", Value::Null)?;
        self.0.preserved.store(true, Ordering::Release);
        self.0.stop.store(true, Ordering::Release);
        self.0.wake.notify();
        self.abandon_replies();
        Ok(())
    }
    /// This attachment hears no more outcomes, so whoever still waits on an
    /// input's is told it is unknown: the input may have run.
    fn abandon_replies(&self) {
        for pending in &mut *self.0.pending.lock().unwrap_or_else(|p| p.into_inner()) {
            if let Some(reply) = pending.reply.take() {
                let _ = reply.send(Err(Rejection::Unacknowledged(STOPPED_INPUT.into())));
            }
        }
    }
    fn close_method(
        &self,
        method: &str,
        args: Value,
        require_exact: bool,
        timeout: Duration,
    ) -> Result<(), String> {
        let args = self.close_args(args, require_exact);
        let result = self.call_until(method, args, Instant::now() + timeout);
        self.publish_close_result(result, require_exact)
    }

    fn close_args(&self, args: Value, require_exact: bool) -> Value {
        #[cfg(target_os = "linux")]
        let _ = require_exact;
        #[cfg(target_os = "macos")]
        let args = {
            let mut args = args;
            if !require_exact
                && self.0.identity.record.build.as_ref().is_some_and(|build| {
                    build
                        .capabilities
                        .iter()
                        .any(|capability| capability == SCOPED_CLOSE)
                })
                && let Value::Array(args) = &mut args
            {
                args.push(json!(SCOPED_CLOSE));
            }
            args
        };
        args
    }

    pub fn close_if_idle_for_resume(
        &self,
        generation: u64,
        detached: DetachedWork,
    ) -> Result<(), String> {
        if detached == DetachedWork::Stop {
            return self.close_method("close_if_idle", json!([generation]), true, TIMEOUT);
        }
        let args = self.close_args(json!([generation, true]), false);
        match self.call("close_if_idle_for_resume", args) {
            // An older helper can spare work through its existing idle close.
            // It may refuse a switch while it reports live background tasks.
            Err(error) if error == UNKNOWN_METHOD => {
                if self.try_stop_if_idle(generation, detached)? {
                    Ok(())
                } else {
                    Err(IDLE_CLOSE_CHANGED.into())
                }
            }
            result => self.publish_close_result(result, false),
        }
    }

    /// As [`Self::close_if_idle_for_resume`], with false proving the helper's
    /// actor was idle at a newer generation and nothing closed. Helpers report
    /// that refusal as [`IDLE_CLOSE_CHANGED`], whatever their version.
    pub fn try_close_if_idle_for_resume(
        &self,
        generation: u64,
        detached: DetachedWork,
    ) -> Result<bool, String> {
        match self.close_if_idle_for_resume(generation, detached) {
            Ok(()) => Ok(true),
            Err(error) if error == IDLE_CLOSE_CHANGED => Ok(false),
            Err(error) => Err(error),
        }
    }

    pub fn try_close_if_idle(&self, generation: u64) -> Result<bool, String> {
        self.try_close_if_idle_with(json!([generation]))
    }
    /// As [`Self::try_close_if_idle`], with `detached` deciding what the
    /// provider leaves running. A helper from before this refuses, closing
    /// nothing.
    pub fn try_stop_if_idle(
        &self,
        generation: u64,
        detached: DetachedWork,
    ) -> Result<bool, String> {
        self.try_close_if_idle_with(json!([generation, detached == DetachedWork::Spare]))
    }
    pub(in crate::chat::runtime) fn supports_provider_retirement(&self) -> bool {
        self.0.identity.record.build.as_ref().is_some_and(|build| {
            build
                .capabilities
                .iter()
                .any(|capability| capability == PROVIDER_RETIREMENT)
        })
    }

    pub(in crate::chat::runtime) fn try_retire_idle_provider(
        &self,
        generation: u64,
        detached: DetachedWork,
    ) -> Result<bool, String> {
        let expires_at =
            crate::process::clock::since_boot().map_err(|error| error.to_string())? + TIMEOUT;
        let deadline = Instant::now() + TIMEOUT;
        let response = self.call_until(
            "try_retire_idle_provider",
            json!([generation, detached == DetachedWork::Spare, expires_at]),
            deadline,
        );
        if response.is_err() {
            // The exchange can disconnect early after the helper accepted
            // the request. Keep the daemon reservation until it expires.
            // The observer learns the result of any close already admitted.
            thread::sleep(deadline.saturating_duration_since(Instant::now()));
            self.0.retirement_unconfirmed.store(true, Ordering::Release);
            self.0.wake.notify();
        }
        match response? {
            ConditionalClosePublication::Changed => Ok(false),
            ConditionalClosePublication::Closed(publication) => {
                self.publish_close_result(Ok(*publication), detached == DetachedWork::Stop)?;
                Ok(true)
            }
        }
    }
    fn try_close_if_idle_with(&self, args: Value) -> Result<bool, String> {
        let require_exact = args.get(1).and_then(Value::as_bool) != Some(true);
        let publication = match self.call("try_close_if_idle", self.close_args(args, require_exact))
        {
            Ok(ConditionalClosePublication::Changed) => return Ok(false),
            Ok(ConditionalClosePublication::Closed(publication)) => Ok(*publication),
            Err(error) => Err(error),
        };
        // A lost reply remains uncertain unless the existing exact durable
        // final publication independently proves this provider's cleanup.
        self.publish_close_result(publication, require_exact)
            .map(|()| true)
    }
    fn publish_close_result(
        &self,
        result: Result<ClosePublication, String>,
        require_exact: bool,
    ) -> Result<(), String> {
        let (snapshot, resident) = match result {
            #[cfg(target_os = "macos")]
            Ok(publication) if require_exact && !publication.detached_cleanup_proved => {
                return Err("Retained actor did not prove detached provider cleanup".into());
            }
            Ok(publication) => (publication.snapshot, Some(publication.resident)),
            Err(error) => {
                if !final_snapshot::close_proved_with_scope(
                    &self.0.identity,
                    &self.0.proof,
                    &self.0.source,
                    require_exact,
                )? {
                    return Err(error);
                }
                (final_snapshot::read(&self.0.identity, &self.0.proof, &self.0.source)
                    .map_err(|detail| format!("Provider cleanup is proved, but the exact final publication is unavailable: {detail}"))?, None)
            }
        };
        // Publish the final cursors and stop fence atomically with respect to
        // observer/refresh notifications; no stale live response can intervene.
        self.publish_closed_inner(snapshot, resident);
        (self.0.notify)(Update::RetainedOutcomes);
        Ok(())
    }
    pub fn finish_close(&self) -> Result<(), String> {
        if let Err(error) = self.call::<()>("retire", Value::Null) {
            if !final_snapshot::retirement_proved(&self.0.identity, &self.0.proof)? {
                return Err(error);
            }
            return Ok(());
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if final_snapshot::retirement_proved(&self.0.identity, &self.0.proof)? {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err("Final outcomes are acknowledged, but exact helper retirement has not completed; retain its cleanup owner".into());
            }
            thread::sleep(Duration::from_millis(10));
        }
    }
    pub(crate) fn decide_detached_work(&self, detached: DetachedWork) {
        self.0
            .spare_detached
            .store(detached == DetachedWork::Spare, Ordering::Release);
    }
    /// A helper from before sparing ignores the decision and stops it all.
    pub fn close(&self) -> Result<(), String> {
        let spare = self.0.spare_detached.load(Ordering::Acquire);
        self.close_method("close", json!([spare]), !spare, CLOSE_TIMEOUT)
    }
}
impl RemoteActor {
    fn cancel_startup(&self) -> Option<Arc<StartupOwner>> {
        let mut startup = self.0.startup.lock().unwrap_or_else(|p| p.into_inner());
        let startup = startup.as_mut()?;
        startup.owner.cancel();
        if !startup.committing {
            startup.release_control();
        }
        Some(startup.owner.clone())
    }

    fn original_startup_exit(&self) -> Option<HelperExit> {
        self.0
            .startup
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()?
            .owner
            .progress
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .exit
    }
}
impl chat::protocol::LaunchCleanup for RemoteActor {
    fn request_startup_cancel(&self) {
        if let Some(owner) = self.cancel_startup() {
            owner.request_startup_cancel();
        }
    }

    fn startup_cleanup_proof(&self) -> Option<chat::protocol::LaunchOutcome> {
        self.0
            .startup
            .try_lock()
            .ok()?
            .as_ref()?
            .owner
            .startup_cleanup_proof()
    }

    fn retained_startup_identity(&self) -> Option<ActorIdentity> {
        Some(self.identity())
    }

    fn startup_needs_semantic_cleanup(&self) -> bool {
        self.state().installed || self.original_startup_exit() == Some(HelperExit::SemanticClosure)
    }

    fn startup_ended_uninstalled(&self) -> bool {
        has_frame_capability(&self.0.identity.record, STARTUP_EXIT_CAPABILITY)
            && self.original_startup_exit() == Some(HelperExit::PrivateStartup)
    }

    fn startup_reaped(&self) -> bool {
        self.0
            .startup
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .is_some_and(|startup| {
                startup
                    .owner
                    .progress
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .reaped
            })
    }

    fn cleanup(&self) -> Result<chat::protocol::LaunchOutcome, String> {
        let owner = self
            .cancel_startup()
            .ok_or("Retained actor lacks its original startup waiter")?;
        if self.startup_needs_semantic_cleanup() {
            return Err("Installed retained actor requires semantic retirement".into());
        }
        let outcome = owner.cleanup()?;
        if self.startup_needs_semantic_cleanup() {
            return Err("Installed retained actor requires semantic retirement".into());
        }
        Ok(outcome)
    }
}
impl Drop for Remote {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.wake.notify();
        if let Some(worker) = self
            .worker
            .get_mut()
            .unwrap_or_else(|p| p.into_inner())
            .take()
        {
            // is_finished can precede OS thread/TLS destruction. This worker
            // only observes retained metadata; detach never proves cleanup.
            drop(worker);
        }
        // A committed proxy disappearing is a detach, including daemon death.
        // Startup EOF, held until commit, owns uninstalled launch rollback.
    }
}

fn close_only_terminal_projection(
    previous: &chat::Session,
    next: &chat::Session,
    proof: &HostSessionProof,
    no_pair_or_console: bool,
) -> bool {
    match (&previous.terminal, &next.terminal) {
        (None, None) => true,
        // A conversion startup may still carry its issued historical terminal
        // before the HOST's unpair ACK. The helper has never owned a pair or
        // console in this state; cleanup may discard only that stale view.
        (Some(_), None) => no_pair_or_console,
        (Some(old), Some(new)) => {
            if new.continuity.live_proof().as_ref() != Some(proof) {
                return false;
            }
            let mut normalized = new.clone();
            normalized.continuity = old.continuity.clone();
            &normalized == old
        }
        _ => false,
    }
}
/// `reply`, passed on no sooner than `lateness` from now, as a helper held up
/// on a loaded computer acknowledges an input it already ran. See
/// [`super::fixture_refusal`].
#[cfg(debug_assertions)]
fn acknowledge_late(
    reply: crossbeam_channel::Receiver<Result<(), Rejection>>,
    lateness: Duration,
) -> crossbeam_channel::Receiver<Result<(), Rejection>> {
    let due = Instant::now() + lateness;
    let (late, receiver) = crossbeam_channel::bounded(1);
    thread::spawn(move || {
        let outcome = reply.recv();
        thread::sleep(due.saturating_duration_since(Instant::now()));
        if let Ok(outcome) = outcome {
            let _ = late.send(outcome);
        }
    });
    receiver
}
fn validate_attachment(
    request: &Invocation,
    epoch: uuid::Uuid,
    proof: &HostSessionProof,
    close_only: bool,
) -> Result<(), String> {
    if request.epoch != Some(epoch) || &request.proof != proof {
        return Err(
            "Retained actor attachment was superseded; stale input and ACKs are refused".into(),
        );
    }
    if close_only && !close_only_method(&request.method) {
        return Err(close_only_refusal());
    }
    Ok(())
}

fn presentation_metadata(response: &crate::terminal_ipc::ServerResponse) -> Option<&Snapshot> {
    match response {
        crate::terminal_ipc::ServerResponse::ChatSnapshot { snapshot, .. } => snapshot.as_ref(),
        crate::terminal_ipc::ServerResponse::ChatUpdate { update, .. } => Some(&update.metadata),
        _ => None,
    }
}

fn validate_presentation_codec(version: u16) -> Result<(), String> {
    if version != crate::terminal_ipc::PROTOCOL_VERSION {
        return Err("Retained binary presentation requires a matching wire version".into());
    }
    Ok(())
}

/// Hands an input whose send unwound to the pump to settle.
struct UnwindingSend<'a> {
    actor: &'a RemoteActor,
    identity: Option<InputIdentity>,
}

impl Drop for UnwindingSend<'_> {
    fn drop(&mut self) {
        if let Some(identity) = self.identity.take() {
            tracing::warn!(
                sequence = identity.sequence,
                "a retained input's send unwound; its delivery is unknown"
            );
            self.actor.await_retransmission(&identity, None);
        }
    }
}

#[cfg(test)]
thread_local! {
    /// Has this thread's next send of a retained input panic.
    pub(super) static PANIC_SEND: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// An input given its place in the helper's order, yet to be sent.
struct ReservedInput {
    identity: InputIdentity,
    payload: serde_json::Value,
    response: crossbeam_channel::Receiver<Result<(), Rejection>>,
}

fn close_only_refusal() -> String {
    "This retained actor attachment is close-only; provider input and ownership preservation are refused".into()
}
fn close_only_method(method: &str) -> bool {
    matches!(
        method,
        "state"
            | "watch"
            | "execution_environment"
            | "exit_recovery_queue"
            | "recognize_sources"
            | "snapshot"
            | "presentation"
            | "presentation_codec"
            | "presentation_binary"
            | "visible"
            | "observe"
            | "readiness"
            | "outbox"
            | "outbox_unacked"
            | "ack_loss"
            | "ack_outbox"
            | "input_receipt"
            | "input_receipts"
            | "acknowledged_inputs"
            | "terminal_inputs"
            | "retire_acknowledged_inputs"
            | "ack_inputs"
            | "update_source"
            | "close_if_idle"
            | "close_if_idle_for_resume"
            | "try_close_if_idle"
            | "close"
            | "retire"
    )
}

fn published_source(
    source: &chat::Session,
    confirmed: Option<&str>,
    continuity: &chat::NativeContinuity,
) -> chat::Session {
    let mut projected = source.clone();
    if let Some(confirmed) = confirmed {
        projected.launch.session_id = Some(confirmed.to_owned());
    }
    projected.native_continuity = continuity.clone();
    projected
}
fn validate_source_lineage(lineage: &[chat::Session]) -> Result<(), String> {
    let retained = serde_json::to_vec(lineage)
        .map_err(|error| error.to_string())?
        .len();
    if lineage.len() > 1024 || retained > 4 * 1024 * 1024 {
        return Err("Retained source lineage capacity reached".into());
    }
    Ok(())
}

fn validate_pair(
    source: &chat::Session,
    console: Option<&crate::model::LaunchRecipe>,
    pair: Option<&crate::terminal::holder::Record>,
    previous: Option<&crate::terminal::holder::Record>,
) -> Result<(), String> {
    if source.terminal.is_some() != pair.is_some()
        || pair.is_some_and(|record| {
            record.terminal != source.id
                || record.kind != Kind::Terminal
                || !registry::record_application_matches(record)
                || source
                    .proof
                    .as_ref()
                    .is_none_or(|proof| proof.boot_id != record.boot)
                || previous.is_some_and(|old| old != record)
        })
    {
        return Err("Paired view does not retain the exact original terminal holder".into());
    }
    if (console.is_some() && source.terminal.is_none())
        || source.terminal.as_ref().is_some_and(|terminal| {
            terminal.id != source.id
                || terminal.continuity.live_proof().as_ref() != source.proof.as_ref()
                || match console {
                    Some(recipe) => {
                        &terminal.launch != recipe || terminal.owned_codex_listener.is_some()
                    }
                    None => terminal.owned_codex_listener != source.owned_codex_listener,
                }
        })
    {
        return Err("Paired view changed issued console or native conversation ownership".into());
    }
    Ok(())
}

mod server;
use server::Server;

fn validate_record(record: &Record) -> Result<(), String> {
    if record.kind != Kind::Native
        || !registry::record_application_matches(record)
        || !record.holder.is_current()
        || record.boot != crate::daemon::read_boot_id().map_err(|error| error.to_string())?
        || !record.build.as_ref().is_some_and(|build| {
            build
                .capabilities
                .iter()
                .any(|capability| capability == CAPABILITY)
        })
    {
        return Err("Native holder is incompatible with retained Claude actor protocol; no input was replayed".into());
    }
    Ok(())
}
/// One request to the exact helper behind `socket`, within one absolute
/// deadline. A transport failure names the request it interrupted; the
/// helper's own result is returned unchanged in the decoded frame, so callers
/// can still match the helper's refusals.
fn exchange<T: DeserializeOwned>(
    socket: &std::path::Path,
    record: &Record,
    invocation: &Invocation,
    deadline: Instant,
) -> Result<T, String> {
    (|| {
        let control =
            registry::connect_until(socket, deadline).map_err(|error| error.to_string())?;
        verify_peer(&control, record)?;
        deadline_io::send_until(&control, invocation, deadline)?;
        deadline_io::receive_until(&control, deadline)
    })()
    .map_err(|error| interrupted_request(&invocation.method, error))
}
/// Name the request a transport failure interrupted.
fn interrupted_request(method: &str, error: String) -> String {
    format!("{error} during the `{method}` request")
}
fn verify_peer(control: &UnixStream, record: &Record) -> Result<(), String> {
    let credentials = peer(control)?;
    if credentials.uid != crate::daemon::current_uid()
        || u32::try_from(record.holder.pid).ok() != Some(credentials.pid)
        || !record.holder.is_current()
    {
        return Err("Retained actor socket peer identity changed".into());
    }
    Ok(())
}
/// [`verify_peer`] again once the helper has replied. A connected stream's
/// peer cannot change, so the pid proved before the request still names it;
/// what can change is whether that holder is still current. The pid is not
/// read again: Darwin stops reporting it once the peer closes, which the
/// helper may already have done after replying. The uid still answers.
fn verify_replied_peer(control: &UnixStream, record: &Record) -> Result<(), String> {
    if crate::pinned_process::peer_uid(control).map_err(|error| error.to_string())?
        != crate::daemon::current_uid()
        || !record.holder.is_current()
    {
        return Err("Retained actor socket peer identity changed".into());
    }
    Ok(())
}
fn authorize_reader(proof: &HostSessionProof) -> Result<(), String> {
    let paths = crate::daemon::RuntimePaths::discover().map_err(|error| error.to_string())?;
    let owner = authority_result(crate::daemon::lease_owner(&paths.lock, proof))?;
    if owner != std::process::id() {
        return Err("Retained evidence reader does not own the current daemon lease".into());
    }
    Ok(())
}
fn validate_evidence_record(record: &Record, proof: &HostSessionProof) -> Result<(), String> {
    if !RemoteActor::is_record(record)
        || !registry::record_application_matches(record)
        || record.boot != proof.boot_id
        || !proof.is_complete()
        || record.boot != crate::daemon::read_boot_id().map_err(|error| error.to_string())?
    {
        return Err("Retained evidence belongs to another helper protocol, role, or boot".into());
    }
    Ok(())
}
fn authorize(control: &UnixStream, proof: &HostSessionProof) -> Result<(), String> {
    let credentials = peer(control)?;
    let paths = crate::daemon::RuntimePaths::discover().map_err(|error| error.to_string())?;
    let owner = authority_result(crate::daemon::lease_owner(&paths.lock, proof))?;
    if credentials.uid != crate::daemon::current_uid() || credentials.pid != owner {
        return Err("CAGENTS_ACTOR_AUTHORITY_UNCONFIRMED: Retained actor caller does not own the current daemon lease".into());
    }
    Ok(())
}
/// The peer's credentials. On Darwin the pid is only a candidate, which every
/// caller compares to a process it has already proven.
fn peer(control: &UnixStream) -> Result<crate::pinned_process::PeerCredentials, String> {
    crate::pinned_process::peer_credentials(control).map_err(|error| error.to_string())
}
fn send(control: &UnixStream, value: &impl Serialize, timeout: Duration) -> Result<(), String> {
    deadline_io::send_until(control, value, Instant::now() + timeout)
}
fn receive<T: DeserializeOwned>(control: &UnixStream, timeout: Duration) -> Result<T, String> {
    deadline_io::receive_until(control, Instant::now() + timeout)
}
fn disconnected(control: &UnixStream) -> Result<bool, String> {
    let mut event = libc::pollfd {
        fd: control.as_raw_fd(),
        events: libc::POLLHUP | libc::POLLERR,
        revents: 0,
    };
    if unsafe { libc::poll(&mut event, 1, 0) } < 0 {
        return Err(std::io::Error::last_os_error().to_string());
    }
    Ok(event.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0)
}
/// This actor is a subreaper, so every orphaned tool descendant of its
/// provider becomes its child. Reap the exited ones while it serves; the
/// provider and scope requests spawn through `adopted_orphans`, which reserves
/// their statuses for their owners. Nothing here signals a live child.
///
/// A sweep runs when a child exits, read from [`ChildEvents`], so an idle
/// actor does not wake. Without that descriptor, as when another thread
/// receives SIGCHLD on Linux or the signal is suppressed on Darwin, it runs
/// every [`Self::INTERVAL`] instead.
///
/// The helper has no log sink, so a failed sweep is retried after
/// [`Self::INTERVAL`] rather than reported here. Its durable symptom is the
/// per-holder zombie count that `cagents diagnostics` observes from outside
/// the process.
struct OrphanSweep {
    children: Option<ChildEvents>,
    /// When the next sweep is due without a child exit.
    due: Option<Instant>,
}
impl OrphanSweep {
    const INTERVAL: Duration = Duration::from_millis(250);
    /// Bounds one pass so a large backlog cannot stall the serve loop.
    const LIMIT: usize = 4096;

    fn new(children: Option<ChildEvents>) -> Self {
        Self {
            children,
            // Children may have exited before the descriptor existed.
            due: Some(Instant::now()),
        }
    }

    /// Readable when a child has exited.
    fn wakeup(&self) -> Option<RawFd> {
        self.children.as_ref().map(ChildEvents::fd)
    }

    /// How long the serve loop may wait before the next sweep, if it is
    /// waiting on [`Self::wakeup`] instead.
    fn until_due(&self) -> Option<Duration> {
        self.due
            .map(|due| due.saturating_duration_since(Instant::now()))
    }

    fn run_if_due(&mut self, woken: bool) {
        if woken
            && let Some(children) = &self.children
            && children.drain().is_err()
        {
            // An unreadable descriptor cannot be trusted to wake us again.
            self.children = None;
        }
        if woken || self.due.is_some_and(|due| Instant::now() >= due) {
            self.run();
        }
    }

    fn run(&mut self) {
        self.due = self
            .children
            .is_none()
            .then(|| Instant::now() + Self::INTERVAL);
        match crate::daemon::adopted_orphans::reap_exited(Self::LIMIT) {
            // Continue the backlog on the next serve iteration: its exits
            // were already read from the descriptor.
            Ok(sweep) if sweep.truncated => self.due = Some(Instant::now()),
            Ok(_) => {}
            // No further exit may come to retry it.
            Err(_) => self.due = Some(Instant::now() + Self::INTERVAL),
        }
    }
}
/// Only after the actor's ChildGuard has joined: no competing provider reaper
/// remains. A child PID cannot be recycled until this sole reaper consumes it.
/// Ends what the provider left under this helper as `detached` decides:
/// - `Stop` stops every child and returns once none remain;
/// - `Spare` reaps the children that have exited and signals none, as a
///   terminal leaves what an exited CLI left running. The provider itself is
///   gone: the actor's ChildGuard has stopped and reaped it.
fn reap_orphans(detached: DetachedWork, cleanup_proved: bool) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    let _ = cleanup_proved;
    if detached == DetachedWork::Spare {
        return crate::daemon::adopted_orphans::reap_exited(usize::MAX)
            .map(drop)
            .map_err(|error| error.to_string());
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        #[cfg(target_os = "linux")]
        let children =
            std::fs::read_to_string(format!("/proc/self/task/{}/children", std::process::id()))
                .map_err(|error| error.to_string())?;
        #[cfg(target_os = "linux")]
        let children = children
            .split_whitespace()
            .filter_map(|pid| pid.parse::<i32>().ok());
        #[cfg(target_os = "macos")]
        let children =
            crate::daemon::owned_children::direct_children().map_err(|error| error.to_string())?;
        for pid in children {
            // SAFETY: this helper is now the sole reaper. A child in its
            // wait set cannot have its PID reused until this helper reaps it.
            unsafe {
                libc::kill(pid, libc::SIGKILL);
            }
        }
        loop {
            match unsafe { libc::waitpid(-1, std::ptr::null_mut(), libc::WNOHANG) } {
                pid if pid > 0 => continue,
                0 => break,
                _ if std::io::Error::last_os_error().raw_os_error() == Some(libc::ECHILD) => {
                    #[cfg(target_os = "macos")]
                    if !cleanup_proved {
                        return Err("The provider stopped, but macOS could not confirm cleanup of detached processes".into());
                    }
                    return Ok(());
                }
                _ if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) => {
                    continue;
                }
                _ => return Err(std::io::Error::last_os_error().to_string()),
            }
        }
        if Instant::now() >= deadline {
            return Err(
                "Retained actor descendants have not finished cleanup; ownership is retained"
                    .into(),
            );
        }
        thread::sleep(Duration::from_millis(10));
    }
}
/// The daemon dispatches this after Rust runtime initialization. Ordinary
/// invocations do not inspect descriptors or alter process lifecycle state.
pub(crate) fn run_helper_if_requested() -> Option<Result<std::process::ExitCode, String>> {
    let arguments: Vec<_> = std::env::args_os().skip(1).collect();
    if arguments
        .first()
        .is_none_or(|argument| argument != ARGUMENT)
    {
        return None;
    }
    Some((|| {
        if arguments.len() != 2 {
            return Err("Retained actor helper requires exactly one control descriptor".into());
        }
        let fd = arguments[1]
            .to_str()
            .and_then(|text| {
                let fd = text.parse::<RawFd>().ok()?;
                (fd > 2 && fd.to_string() == text).then_some(fd)
            })
            .ok_or("Retained actor helper control descriptor is invalid")?;
        crate::descriptor::validate_connected_unix_stream(fd)
            .map_err(|error| format!("Invalid retained helper control: {error}"))?;
        // SAFETY: the exact helper-only descriptor has been checked as a
        // connected Unix stream socket and is now owned by this dispatch.
        let control = unsafe { UnixStream::from_raw_fd(fd) };
        let startup: Startup = match receive(&control, Duration::from_secs(30)) {
            // The socket closed before any startup frame was admitted, so
            // this helper has no provider or descendants to reap.
            Err(_) if disconnected(&control).unwrap_or(false) => {
                return Ok(std::process::ExitCode::from(
                    HelperExit::PrivateStartup as u8,
                ));
            }
            result => result?,
        };
        authorize(
            &control,
            startup
                .source
                .proof
                .as_ref()
                .ok_or("Retained startup lacks proof")?,
        )?;
        // No provider, signal policy, subreaper or enrollment work occurs
        // until the connected peer proves current daemon lease ownership.
        unsafe {
            libc::signal(libc::SIGPIPE, libc::SIG_IGN);
            libc::signal(libc::SIGCHLD, libc::SIG_DFL);
        }
        crate::process::set_name(c"cagents-native");
        crate::daemon::owned_children::initialize_provider_owner()
            .map_err(|error| error.to_string())?;
        // Every child spawned from here on must register with the sweep.
        crate::daemon::adopted_orphans::become_sweeper();
        // Before any other thread starts: on Linux all of them must inherit
        // the blocked SIGCHLD that wakes the sweep, while Darwin's kqueue
        // records it whichever thread it reaches. Without it the sweep polls
        // instead.
        let children = ChildEvents::new().ok();
        let mut detached = DetachedWork::Stop;
        let mut launch_attempted = false;
        let mut cleanup_proved = false;
        let mut exit = HelperExit::PrivateStartup;
        let result = (|| {
            crate::daemon::seal_inherited_descriptors().map_err(|error| error.to_string())?;
            let mut server = Server::start(
                startup,
                &control,
                crate::daemon::process_scope::enroll_hosted_holder,
                || launch_attempted = true,
            )?;
            let served = control
                .try_clone()
                .map_err(|error| error.to_string())
                .and_then(|startup| server.serve(startup, children));
            #[cfg(target_os = "macos")]
            if served.is_err() && server.detached == DetachedWork::Stop {
                server.actor.decide_detached_work(DetachedWork::Stop);
                let _ = server.actor.close();
                let _ = server.actor.stop_observed_detached();
            }
            detached = server.detached;
            cleanup_proved = server.actor.detached_cleanup_proved();
            if server.installed || server.retirement_published {
                exit = HelperExit::SemanticClosure;
            }
            served
        })();
        if let Err(error) = result {
            let _ = send(&control, &Err::<Attached, _>(error), TIMEOUT);
        }
        // Only a helper that never installed can clear its private startup
        // intent on actual reaping. An installed actor also needs a separate
        // semantic retirement receipt.
        // What the provider left running when a close let it quit as its CLI
        // does is the user's, not the provider's.
        #[cfg(target_os = "macos")]
        if !launch_attempted {
            return Ok(std::process::ExitCode::from(exit as u8));
        }
        #[cfg(target_os = "linux")]
        let _ = launch_attempted;
        #[cfg(target_os = "macos")]
        if !cleanup_proved {
            // An unfinished actor may still own the registered child.
            // Never use a raw wait when that custody remains uncertain.
            return Err("Retained actor has no complete descendant cleanup receipt".into());
        }
        reap_orphans(detached, cleanup_proved)?;
        Ok(std::process::ExitCode::from(exit as u8))
    })())
}
/// The executable a retained helper runs: this daemon itself, except in tests.
/// A test binary is no daemon, so it needs the same-head `cagentsd` the gate
/// builds and names. A daemon built with `test-support` takes that name too
/// when it is given, and is itself otherwise, as when an integration test runs
/// it with a cleared environment.
/// Answers to side questions for the daemon's polls, each with when a poll
/// first reported it.
type SideAnswers = Vec<(Option<Instant>, chat::SideAnswer)>;

/// How long an answer stays in what the helper reports once a poll has
/// carried it. The daemon hands each on once, so an answer is repeated only
/// until it ages out rather than in every later poll, and one no poll has
/// carried yet stays until one does.
const SIDE_ANSWER_KEPT_FOR: Duration = Duration::from_secs(30);

/// Keep the latest few answers for the daemon's next poll. A window that is
/// still waiting needs only its own.
fn remember_side_answer(answers: &Mutex<SideAnswers>, answer: chat::SideAnswer) {
    const KEPT: usize = 8;
    let mut answers = answers.lock().unwrap_or_else(|p| p.into_inner());
    answers.retain(|(_, previous)| previous.id != answer.id);
    if answers.len() >= KEPT {
        answers.remove(0);
    }
    answers.push((None, answer));
}

/// The answers a poll reports, after forgetting those it has had long enough.
fn pending_side_answers(answers: &Mutex<SideAnswers>) -> Vec<chat::SideAnswer> {
    let mut answers = answers.lock().unwrap_or_else(|p| p.into_inner());
    answers.retain(|(reported, _)| reported.is_none_or(|at| at.elapsed() < SIDE_ANSWER_KEPT_FOR));
    let now = Instant::now();
    answers
        .iter_mut()
        .map(|(reported, answer)| {
            reported.get_or_insert(now);
            answer.clone()
        })
        .collect()
}

fn test_helper_executable() -> Result<Option<PathBuf>, String> {
    #[cfg(any(test, feature = "test-support"))]
    if let Some(path) = std::env::var_os("CAGENTS_TEST_RETAINED_ACTOR_HELPER") {
        use std::os::unix::fs::PermissionsExt;
        let path = PathBuf::from(path);
        if !path.is_absolute() {
            return Err("Retained-helper test executable must be absolute".into());
        }
        let metadata = path.metadata().map_err(|error| error.to_string())?;
        if !metadata.is_file() || metadata.permissions().mode() & 0o111 == 0 {
            return Err("Retained-helper test executable is not an executable file".into());
        }
        return Ok(Some(path));
    }
    if crate::test_binary::is_test_binary() {
        return Err("Actual retained-helper tests require CAGENTS_TEST_RETAINED_ACTOR_HELPER pointing to the same-head cagentsd binary".into());
    }
    Ok(None)
}

fn confirm_installed_snapshot(state: &mut Snapshot) {
    let durable = chat::NativeContinuity::RetainedClaudeActor { protocol: PROTOCOL };
    if state.native_continuity != durable {
        state.native_continuity = durable;
        state.generation = state.generation.saturating_add(1);
    }
}
fn authority_result<T, E: std::fmt::Display>(result: Result<T, E>) -> Result<T, String> {
    result.map_err(|error| format!("CAGENTS_ACTOR_AUTHORITY_UNCONFIRMED: {error}"))
}
fn terminal_endpoint_error(error: &str, holder_current: bool) -> bool {
    !holder_current
        || error.contains("attachment was superseded")
        || error.starts_with("CAGENTS_ACTOR_AUTHORITY_UNCONFIRMED:")
}

#[cfg(test)]
mod tests;

// Runs the real helper beneath a private subreaper, which only Linux has.
#[cfg(all(test, target_os = "linux"))]
#[path = "recognition_tests.rs"]
mod recognition_tests;

#[cfg(test)]
#[path = "identity_tests.rs"]
mod identity_tests;

#[cfg(test)]
#[path = "transport_deadline_tests.rs"]
mod deadline_tests;

#[path = "transport_reads.rs"]
mod reads;

#[path = "transport_connections.rs"]
mod connections;

#[cfg(test)]
#[path = "transport_connection_tests.rs"]
mod connection_tests;

#[cfg(test)]
#[path = "transport_push_tests.rs"]
mod push_tests;

#[cfg(any(test, feature = "test-support"))]
#[path = "transport_scripted_helper.rs"]
pub mod scripted_helper;

#[path = "transport_push.rs"]
mod push;

#[path = "transport_binary.rs"]
mod binary;

fn has_frame_capability(record: &Record, name: &str) -> bool {
    record.build.as_ref().is_some_and(|build| {
        build
            .capabilities
            .iter()
            .any(|capability| capability == name)
    })
}

#[cfg(test)]
mod frame_capability_tests;
