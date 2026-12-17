//! Daemon-owned, non-PTY provider actor. Detaching never stops its transport.
use super::native_holder::Holder;
#[cfg(target_os = "linux")]
use super::native_holder::NativeExit;
use super::{
    AgentAddress, Command, Event, Item, ItemContent, Phase, Snapshot, Subagent, ToolStatus,
    protocol::{
        Adapter, EmbeddedFrame, HeldStop, ProcessSpec, PromptAcknowledgement, SetupError, Step,
        TransportSpec,
    },
};
use crate::account::LiveReport;
use crate::agent::ActivityState;
use crate::agent_execution::mailbox::{ReceiptLookup, Recognizer as MailboxRecognizer};
use crate::daemon::owned_children::DetachedWork;
#[cfg(any(test, feature = "test-support"))]
pub use std::sync::atomic::AtomicUsize;
use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    io::{Read, Write},
    os::{
        fd::AsRawFd,
        unix::{net::UnixStream, process::CommandExt},
    },
    process::{Child, Command as Process, Stdio},
    sync::{
        Arc, Mutex, TryLockError,
        atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
mod child_diagnostics;
mod child_text_copy;
#[cfg(any(test, feature = "test-support"))]
pub mod courier_tests;
mod delivery;
mod login_probe;
use crate::chat::DeliveryKey;
pub use delivery::Deliveries;
mod execution;
mod handle;
#[cfg(target_os = "linux")]
mod provider_exec;
pub use handle::CompactionOwner;
pub use handle::ReadFailure;
#[cfg(any(test, feature = "test-support"))]
pub use handle::RetainedInputOutcome;
pub use handle::{Handle, InteractiveTurn, ProviderState};
/// Process evidence only, without the reader lease: no retirement authority.
pub use retained_actor::execution_exit::abandoned as retained_actor_abandoned;
pub use retained_actor::execution_exit::codex_abandoned as codex_execution_abandoned;
pub(super) use retained_actor::execution_exit::codex_owner_abandoned;
#[cfg(target_os = "linux")]
pub(super) use retained_actor::execution_exit::{native_holder_exit, wait_for_exact_exit};
#[cfg(any(test, feature = "test-support"))]
pub use retained_actor::journal::ContinuityLoss;
pub use retained_actor::journal::OutboxEntry;
#[cfg(any(test, feature = "test-support"))]
pub use retained_actor::transport::scripted_helper::{Script, ScriptedHelper};
#[cfg(all(target_os = "linux", any(test, feature = "test-support")))]
pub use retained_actor::transport::startup_observation;
pub use retained_actor::transport::{ActorIdentity, RetirementInspection, VerifiedRetirement};
mod retained_actor;
/// Synthetic retained-actor receipts for the daemon's collection tests.
#[cfg(any(test, feature = "test-support"))]
pub use retained_actor::receipt_fixture as retained_receipt_fixture;
pub use retained_actor::{
    collect_final_snapshot_storage, export_final_snapshots_for_downgrade,
    start_final_snapshot_storage,
};
mod store;
pub use store::Unread;
mod websocket;
pub use store::Store;
#[cfg(test)]
pub(crate) use store::history_test;

/// The refusal to interrupt a run that has already stopped being the
/// provider's active turn, so a caller can tell a turn that ended first
/// from a provider that would not stop.
pub const RUN_NO_LONGER_ACTIVE: &str = "The requested run is no longer the provider's active turn";

/// The refusal of a conditional idle close whose actor was idle at a newer
/// generation. Nothing closed, so the caller may take a new snapshot and
/// retry. A retained helper reports it as this exact text.
pub(crate) const IDLE_CLOSE_CHANGED: &str = "Provider state changed before conditional idle close";

fn session_id_if_available<T>(
    state: &Mutex<T>,
    session_id: impl FnOnce(&T) -> &Option<String>,
) -> Option<Option<String>> {
    let state = match state.try_lock() {
        Ok(state) => state,
        Err(TryLockError::Poisoned(error)) => error.into_inner(),
        Err(TryLockError::WouldBlock) => return None,
    };
    Some(session_id(&state).clone())
}
/// How long a caller waits for the actor to acknowledge a command before its
/// outcome is unknown.
const COMMAND_ACKNOWLEDGEMENT: Duration = Duration::from_secs(10);

/// A command the actor did not acknowledge in time, which it may still run.
fn unacknowledged_command() -> Rejection {
    Rejection::Unacknowledged(
        "Provider command acknowledgement timed out; do not retry blindly".into(),
    )
}

fn diagnostic_copy_item<'a>(
    state: &'a Snapshot,
    id: &str,
    source: &super::TextCopySource,
) -> Option<&'a Item> {
    let index = state
        .text_copy_sources
        .children
        .get(id)?
        .iter()
        .position(|current| current.as_ref() == Some(source))?;
    let item = state
        .subagents
        .iter()
        .find(|agent| agent.id == id)?
        .items
        .get(index)?;
    child_diagnostics::marked(item).then_some(item.as_ref())
}

const FRAME_LIMIT: usize = 32 * 1024 * 1024;
/// A settled provider has no partial frame to preserve. Keep enough space for
/// ordinary protocol lines, but do not make every retained actor keep the
/// largest tool result it has ever received.
const IDLE_FRAME_BUFFER_CAPACITY: usize = 64 * 1024;
const STATE_LIMIT: usize = 1024 * 1024;
const QUEUE_LIMIT: usize = 64 * 1024 * 1024;
const IO_TIMEOUT: Duration = Duration::from_secs(30);
const OWNERSHIP_ACKNOWLEDGEMENT: Duration = Duration::from_secs(10);
/// How long provider frames can keep extending an unfinished initialization.
/// Hooks, MCP servers and a large resume can legitimately outlast `IO_TIMEOUT`.
const STARTUP_LIMIT: Duration = Duration::from_secs(300);
// Pipe EOF may precede the kernel's child-exit publication. Do not turn that
// short interval into an uncertain provider owner, or wait for a live writer.
pub(super) const PROTOCOL_EXIT_GRACE: Duration = Duration::from_millis(100);
/// How long a provider whose input closed for a restart may take to exit on
/// its own, saving its conversation, before it is stopped.
const RESTART_EXIT_GRACE: Duration = Duration::from_secs(2);
const PRESENT_INTERVAL: Duration = Duration::from_millis(50);
/// Frames parsed per poll iteration: bounded so a provider flood cannot starve
/// the stdin writer or queued UI commands.
const FRAMES_PER_POLL: usize = 256;
/// Queued stdin bytes above which new commands wait for the provider to read.
const QUEUE_BACKPRESSURE: usize = QUEUE_LIMIT / 2;

/// History readers to hold before their first frame, by working directory.
/// Start returns once the worker is running, before it applies that frame, so
/// a caller can observe a reader with nothing applied yet. Holding one makes
/// that interleaving certain rather than occasional.
#[cfg(any(test, feature = "test-support"))]
pub static HELD_HISTORY_READERS: Mutex<Vec<(std::path::PathBuf, std::sync::mpsc::Receiver<()>)>> =
    Mutex::new(Vec::new());

/// Hold the next history reader started in `directory` before it applies its
/// initial frame, until the returned sender sends or is dropped.
#[cfg(any(test, feature = "test-support"))]
pub fn hold_history_reader(directory: &std::path::Path) -> std::sync::mpsc::Sender<()> {
    let (release, held) = std::sync::mpsc::channel();
    HELD_HISTORY_READERS
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .push((directory.to_owned(), held));
    release
}

#[cfg(any(test, feature = "test-support"))]
pub fn await_history_release(directory: &std::path::Path) {
    let held = {
        let mut held = HELD_HISTORY_READERS
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        held.iter()
            .position(|(held, _)| held == directory)
            .map(|index| held.remove(index).1)
    };
    if let Some(held) = held {
        let _ = held.recv();
    }
}

/// The refusal of a decline-only answer whose action the provider doesn't
/// read as turning the request down, or whose request is no longer pending.
pub const NOT_A_DECLINE: &str = "A settled run may only decline a current pending request";

#[derive(Clone, Copy)]
enum IdleClose {
    Default,
    Capacity(DetachedWork),
    AccountSwitch(DetachedWork),
    Retirement {
        detached: DetachedWork,
        expires_at: Duration,
    },
}

impl IdleClose {
    fn detached_work(self) -> Option<DetachedWork> {
        match self {
            Self::Default => None,
            Self::Capacity(detached)
            | Self::AccountSwitch(detached)
            | Self::Retirement { detached, .. } => Some(detached),
        }
    }
}

/// How [`Actor::guard_answer`] words its refusals for one kind of
/// answer.
#[derive(Clone, Copy)]
struct AnswerGuard {
    late: &'static str,
    lasting: &'static str,
}

enum ActorCommand {
    RetainedProvider {
        run: Option<crate::model::RunId>,
        command: Command,
        decline_only: bool,
        effects: Arc<AtomicU8>,
    },
    /// Boxed: rare, and several times the size of every other command.
    UpdateSource(Box<SourceUpdate>),
    /// An answer given in the person's place; see [`crate::chat::ReviewedAnswer`].
    Reviewed(Box<crate::chat::ReviewedAnswer>),
    /// The person's answer from outside the conversation; see
    /// [`crate::chat::PendingAnswer`].
    Pending(Box<crate::chat::PendingAnswer>),
    Provider {
        run: Option<crate::model::RunId>,
        command: Command,
        decline_only: bool,
    },
    /// Courier input must not pass over a request arriving after its scan,
    /// and arrives only as its entry says.
    CourierPrompt {
        text: String,
        entry: CourierEntry,
        /// Told once a steer is written and its answer is left to the
        /// provider, so the courier need not wait for that answer.
        written: Option<crossbeam_channel::Sender<()>>,
    },
    IdleCompact(Option<uuid::Uuid>),
    CheckUpdateReadiness(crossbeam_channel::Sender<UpdateReadiness>),
    #[cfg(target_os = "macos")]
    VerifyUpdateRelease,
    PinnedLaunchDirectory(
        crossbeam_channel::Sender<
            Result<
                (
                    crate::agent_execution::DirectoryIdentity,
                    Arc<std::fs::File>,
                ),
                String,
            >,
        >,
    ),
    Interrupt {
        run: Option<crate::model::RunId>,
        including_subagents: bool,
    },
    InterruptTurn {
        generation: u64,
    },
}

struct SourceUpdate {
    source: super::Session,
    execution_console: Option<crate::model::LaunchRecipe>,
    paired_holder: Option<crate::terminal::holder::Record>,
}

/// A refusal before a Step is prepared proves no provider effects; after a
/// Step is admitted, an uncertain acknowledgement never authorizes replay.
struct InputEffects(Option<Arc<AtomicU8>>);
impl InputEffects {
    fn possible(&self) {
        if let Some(effects) = &self.0 {
            effects.store(2, Ordering::Release);
        }
    }
}
impl Drop for InputEffects {
    fn drop(&mut self) {
        if let Some(effects) = &self.0 {
            let _ = effects.compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire);
        }
    }
}

enum CommandRequest {
    Actor(ActorCommand, CommandReply),
    CloseIfIdle(IdleCloseRequest),
}

struct IdleCloseRequest {
    generation: u64,
    mode: IdleClose,
    reply: crossbeam_channel::Sender<Result<bool, Rejection>>,
    deadline: Instant,
    /// Serializes the caller's timeout with publication of the decision.
    acknowledgement: Arc<Mutex<()>>,
}

/// Where the actor answers a command: taken, or why not.
type CommandReply = crossbeam_channel::Sender<Result<(), Rejection>>;

/// How the courier gives a conversation messages from other sessions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CourierEntry {
    /// The conversation is idle; they start its next turn.
    Prompt,
    /// The conversation's turn runs and its agent takes messages into it;
    /// they are steered into that turn, as the person's own would be.
    Steer,
}

/// Why a provider command may not have taken effect.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Rejection {
    /// The actor never took the command, or refused it before effects were possible.
    Refused(String),
    /// The actor did not answer in time, or failed after effects became possible;
    /// the provider may still receive it. Never replay automatically.
    Unacknowledged(String),
}

/// Retained actors carry admission refusals as strings in their input receipts.
const RUN_BUSY: &str = "The provider is no longer idle for the accepted run";
const COURIER_BUSY: &str = "The conversation is no longer idle for courier delivery, or the person's queued message goes first";
const COURIER_NOT_STEERABLE: &str = "The conversation's turn no longer takes a message from another session, or what the person queued or must answer goes first";
const COMPACT_UNSUPPORTED: &str = "This conversation does not support compaction";
const COMPACTION_PENDING: &str = "A compaction request is still waiting for the provider";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdleCompaction {
    Submitted,
    Busy,
    /// The command was refused before any effect and admission may recover
    /// without emitting an idle edge.
    Retry,
    Unsupported,
}

impl Rejection {
    /// The actor declined an exact run at its prompt admission check, before
    /// any provider write or possible effect.
    pub fn run_busy(&self) -> bool {
        matches!(self, Self::Refused(reason) if reason == RUN_BUSY)
    }
}

/// A conversation's answer to the courier's prompt. A steer's provider can
/// give it after the courier has stopped waiting, so the courier may take it
/// later instead.
pub struct CourierAnswer {
    reply: delivery::Reply,
    admitted: bool,
}

impl CourierAnswer {
    fn answered(outcome: Result<(), Rejection>) -> Self {
        let (reply, answer) = crossbeam_channel::bounded(1);
        let _ = reply.send(outcome);
        Self {
            reply: answer,
            admitted: true,
        }
    }

    /// An answer still to come, from a conversation that has `admitted` the
    /// prompt or has yet to reach it.
    pub(crate) fn pending(reply: delivery::Reply, admitted: bool) -> Self {
        Self { reply, admitted }
    }

    /// Whether the conversation took the prompt in for its provider, whose
    /// answer is to come, rather than having yet to reach it: a local actor
    /// wrote it to the provider, or a retained conversation's helper
    /// admitted it.
    pub fn admitted(&self) -> bool {
        self.admitted
    }

    /// The answer, if it comes within `wait`.
    pub fn within(&self, wait: Duration) -> Option<Result<(), Rejection>> {
        match self.reply.recv_timeout(wait) {
            Ok(outcome) => Some(outcome),
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => None,
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => Some(Err(unanswered())),
        }
    }

    /// The answer, however long it takes. A conversation that goes without
    /// giving one may still have taken the prompt.
    pub fn wait(self) -> Result<(), Rejection> {
        self.reply.recv().unwrap_or_else(|_| Err(unanswered()))
    }
}

fn unanswered() -> Rejection {
    Rejection::Unacknowledged(
        "The conversation went before it said whether it took the courier's prompt".into(),
    )
}

/// A holder's pending answer to whether preparing could release its
/// app-server; see [`LocalHandle::ask_update_release`].
#[cfg(target_os = "macos")]
pub enum UpdateRelease {
    Pending(crossbeam_channel::Receiver<Result<(), Rejection>>),
    Answered(Result<(), Rejection>),
}

#[cfg(target_os = "macos")]
impl UpdateRelease {
    /// The holder's own refusal, if it answers one by `deadline`. Anything
    /// short of a definite answer is `None`: preparing asks again.
    pub fn refusal(self, deadline: Instant) -> Option<String> {
        let answer = match self {
            Self::Pending(response) => response.recv_deadline(deadline).ok()?,
            Self::Answered(answer) => answer,
        };
        match answer {
            Err(Rejection::Refused(reason)) => Some(reason),
            _ => None,
        }
    }
}

impl From<Rejection> for String {
    fn from(rejection: Rejection) -> Self {
        match rejection {
            Rejection::Refused(error) | Rejection::Unacknowledged(error) => error,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum UpdateReadiness {
    Idle,
    Busy,
    Unready,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetainedWaiting {
    Current,
    Superseded,
    Resolved,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum Update {
    /// Helper outbox has uncommitted semantic evidence; wake the host broker.
    RetainedOutcomes,
    Execution {
        run: crate::model::RunId,
        update: crate::agent_execution::Update,
    },
    Attention(crate::notifications::Evidence),
    /// Immutable same-frame context; optional only when the frame context
    /// budget is exhausted. Never resample a later Snapshot for this outcome.
    AttentionContext {
        evidence: crate::notifications::Evidence,
        content: Option<crate::notifications::Content>,
    },
    Presentation,
    Observed {
        generation: u64,
    },
    Activity {
        state: ActivityState,
        generation: u64,
    },
    /// The provider began taking prompts, which leaves activity unchanged.
    Ready,
    /// The parent can accept a new prompt, independently of running children,
    /// or one it already accepted is no longer held behind what the person
    /// queued with the provider, so the courier may start a turn.
    PromptAvailable,
    /// The provider reported on the account the conversation runs on. It
    /// concerns every surface showing the account, whatever this
    /// conversation's visibility, and changes nothing in the snapshot.
    AccountUsage {
        report: LiveReport,
        /// Unix milliseconds at which the runtime read the report.
        observed_at: u64,
    },
    /// The provider said how it addresses another of the conversation's
    /// subagents. Every address known so far, which only accumulate; the
    /// snapshot, whose layout older peers share, holds none.
    AgentAddresses(Vec<AgentAddress>),
    ActiveModel {
        revision: u64,
        model: Option<super::ActiveModel>,
    },
    ConversationNameChanged,
    /// A local conversation's record changed for its Work reader.
    #[serde(skip)]
    RecordChanged,
    /// Local edge for directory readers. Retained helpers carry the failure
    /// in resident metadata, from which the host emits its own edge.
    #[serde(skip)]
    FailureChanged,
    /// The provider has begun a real turn, even if the public activity state
    /// was already Working or the frame also recorded its completion.
    #[serde(skip)]
    TurnStarted {
        generation: u64,
    },
    /// The answer to a side question, for the surfaces showing the
    /// conversation. It changes nothing in the snapshot or the store.
    SideAnswer(super::SideAnswer),
    /// What the provider will run by itself changed, as its outline (see
    /// [`super::Schedule::outline`]), sampled at the snapshot `generation`.
    /// Every subscriber is told, shown or not. A retained helper's is read
    /// from its resident metadata, so this never crosses its wire.
    #[serde(skip)]
    Schedule {
        generation: u64,
        schedule: super::Schedule,
    },
    #[cfg(test)]
    #[serde(skip)]
    LoginVerificationFinished {
        recovered: bool,
    },
}

pub struct ConversationNaming {
    pub session: Option<String>,
    pub provider: Option<String>,
    pub provider_cleared: bool,
    pub opening: Option<super::OpeningTitle>,
}

impl ConversationNaming {
    pub fn title(&self) -> Option<(String, crate::model::ChannelTitleSource)> {
        use crate::model::ChannelTitleSource::{Prompt, Provider};
        self.provider
            .as_deref()
            .and_then(crate::workspace_model::channel_title)
            .map(|title| (title, Provider))
            .or_else(|| {
                self.opening
                    .as_ref()
                    .map(|title| (title.text().to_owned(), Prompt))
            })
    }
}

/// The conversation's prompt cache activity, which the actor records and
/// its handle reads. Like the agent addresses, it stays out of the snapshot,
/// whose layout older peers share.
#[derive(Clone, Default)]
struct PromptCache(Arc<Mutex<crate::chat::prompt_cache::Tracker>>);

impl PromptCache {
    fn observe(&self, evidence: crate::chat::prompt_cache::Evidence) -> bool {
        // Without a clock nothing says when the request started.
        let Some(now) = observed_at() else {
            return false;
        };
        self.0
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .observe(evidence, now)
    }

    fn activity(&self) -> crate::chat::prompt_cache::Activity {
        self.0.lock().unwrap_or_else(|p| p.into_inner()).activity()
    }

    fn model(&self, model: Option<&str>) {
        self.0
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .model(model);
    }
}

#[derive(Clone)]
struct LocalHandle(Arc<Inner>);

struct OwnedSocket(std::path::PathBuf);
impl Drop for OwnedSocket {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        if let Some(directory) = self.0.parent() {
            let _ = std::fs::remove_dir(directory);
        }
    }
}

impl LocalHandle {
    pub(crate) fn same_actor(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}
#[derive(Debug, PartialEq, Eq)]
pub enum TitleUnavailable {
    Busy,
    Poisoned,
}

/// How the provider addresses a conversation's subagents, shared between its
/// actor, which learns them, and its handle, which reports them.
#[derive(Clone, Default)]
struct AgentAddresses(Arc<Mutex<BTreeMap<String, String>>>);

impl AgentAddresses {
    /// Records a step's addresses and says whether any were new. An address
    /// keeps the agent it first named.
    fn learn(&self, addresses: Vec<AgentAddress>) -> bool {
        use std::collections::btree_map::Entry;
        let mut known = self.0.lock().unwrap_or_else(|p| p.into_inner());
        let mut changed = false;
        for AgentAddress { address, subagent } in addresses {
            if let Entry::Vacant(entry) = known.entry(address) {
                entry.insert(subagent);
                changed = true;
            }
        }
        changed
    }

    fn list(&self) -> Vec<AgentAddress> {
        self.0
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .map(|(address, subagent)| AgentAddress {
                address: address.clone(),
                subagent: subagent.clone(),
            })
            .collect()
    }
}

/// Retained helpers publish resident metadata even without a reader. Optional
/// provider work also needs a live attachment to the daemon showing the chat.
struct RetainedObserver {
    changed: Box<dyn Fn() + Send + Sync>,
    connected: Box<dyn Fn() -> bool + Send + Sync>,
}

#[derive(Default)]
struct CompactionReceipts {
    outcomes: VecDeque<(uuid::Uuid, crate::agent_execution::CompactionOutcome)>,
}

struct Inner {
    commands: crossbeam_channel::Sender<CommandRequest>,
    wake: Mutex<UnixStream>,
    state: Arc<Mutex<Snapshot>>,
    confirmed_session: Arc<Mutex<Option<String>>>,
    antigravity_transcript_home: Option<super::protocol::AntigravityTranscriptHome>,
    agent_addresses: AgentAddresses,
    prompt_cache: PromptCache,
    compaction_pending: Arc<AtomicBool>,
    /// Whether the courier may steer messages into the running turn, as the
    /// actor last published it; see [`Actor::publish_activity`].
    courier_steerable: Arc<AtomicBool>,
    compaction_receipts: Arc<Mutex<CompactionReceipts>>,
    visible: Arc<AtomicBool>,
    observe_next: Arc<AtomicBool>,
    record_observer: Option<Arc<AtomicBool>>,
    stop: Arc<AtomicBool>,
    provider_parked: Arc<AtomicBool>,
    completed: Arc<AtomicBool>,
    exited_recovery_queue: Arc<Mutex<Option<Arc<[super::QueuedMessage]>>>>,
    stopped_claude_settings: Arc<Mutex<Option<super::protocol::claude::ResumeSettings>>>,
    draining: Arc<AtomicBool>,
    failure: Arc<Mutex<Option<String>>>,
    worker: Mutex<Option<JoinHandle<()>>>,
    store: Arc<Mutex<Store>>,
    cache_reader: store::CacheReader,
    notify: Arc<dyn Fn(Update) + Send + Sync>,
    execution_environment: crate::terminal_ipc::ChatExecutionEnvironment,
    recovery_environment: BTreeMap<String, String>,
    preserve_native: Arc<AtomicBool>,
    release_native: Arc<AtomicBool>,
    retain_cleanup_receipt: Arc<AtomicBool>,
    /// What closing does with the work the provider already detached, once
    /// its owner decides. See [`DetachedDecision`].
    detached_work: Arc<DetachedDecision>,
    #[cfg(target_os = "macos")]
    completed_descendants: Arc<Mutex<Option<crate::daemon::descendants::Tracker>>>,
    /// The answer to an update review's release question, until read.
    #[cfg(target_os = "macos")]
    update_release: Mutex<Option<crossbeam_channel::Receiver<Result<(), Rejection>>>>,
    detached_native: Arc<Mutex<Option<super::native_holder::Detached>>>,
    retained_native: Arc<Mutex<Option<super::native_holder::Holder>>>,
    native_installed: Arc<AtomicBool>,
    #[cfg(target_os = "linux")]
    native_exit_pending: Arc<AtomicBool>,
    history_only: bool,
    provider_process: Arc<Mutex<Option<crate::daemon::holder_registry::Process>>>,
    /// The running process's launch policy. A restart in a new permission
    /// mode replaces it; see [`Adapter::take_restart`].
    provider_policy: Arc<Mutex<ProviderPolicy>>,
    stopped_antigravity_policy:
        Arc<Mutex<Option<super::protocol::acp::antigravity::StartupPermissionPolicy>>>,
    /// Milliseconds a launched server spent blocked behind another process's
    /// file lock before accepting. See [`Handle::startup_lock_wait`].
    startup_lock_wait: Arc<AtomicU64>,
    launch_account_scope: Result<crate::account::scope::LaunchAccountScope, String>,
    #[cfg(any(test, feature = "test-support"))]
    #[cfg_attr(not(test), allow(dead_code))]
    idle_frame_buffer_capacity: Arc<AtomicUsize>,
}

/// What a running provider process was launched to allow.
#[derive(Clone, Default)]
pub(super) struct ProviderPolicy {
    pub(super) delegation_restriction: Option<crate::agent_execution::permission::Restriction>,
    pub(super) antigravity_startup:
        Option<super::protocol::acp::antigravity::StartupPermissionPolicy>,
    codex_idle: Option<super::protocol::codex::IdleResumePolicy>,
}

impl ProviderPolicy {
    fn of(adapter: &dyn Adapter) -> Self {
        Self {
            delegation_restriction: adapter.delegation_restriction(),
            antigravity_startup: adapter.antigravity_startup_policy(),
            codex_idle: adapter.codex_idle_policy(),
        }
    }
}

enum NativeOwnership {
    New(
        Box<super::Session>,
        BTreeMap<String, String>,
        Option<UpgradeRestoreQueueBudget>,
    ),
    Adopted(
        Box<super::native_holder::Holder>,
        crate::daemon::holder_registry::Process,
    ),
}

/// File-lock wait shared by the daemon's entire upgrade restore. An actor
/// charges each sample as it waits, even before it can publish a chat.
#[derive(Clone)]
pub struct UpgradeRestoreQueueBudget(Arc<AtomicU64>);

impl Default for UpgradeRestoreQueueBudget {
    fn default() -> Self {
        const LIMIT: Duration = Duration::from_secs(60);
        Self(Arc::new(AtomicU64::new(LIMIT.as_nanos() as u64)))
    }
}

impl UpgradeRestoreQueueBudget {
    fn exhausted_after(&self, waited: Duration) -> bool {
        let nanos = u64::try_from(waited.as_nanos()).unwrap_or(u64::MAX);
        let before = self
            .0
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |remaining| {
                Some(remaining.saturating_sub(nanos))
            })
            .expect("the lock queue budget debit always updates the counter");
        nanos >= before
    }
}

/// Why the provider actor did not queue a command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum QueueRefusal {
    /// The actor has finished or is shutting down.
    Closed,
    /// Its command queue is full for now.
    Full,
}
impl QueueRefusal {
    const fn message(self) -> &'static str {
        match self {
            Self::Closed => "Provider actor is no longer accepting commands",
            Self::Full => "Chat command queue is full",
        }
    }
}

impl From<QueueRefusal> for String {
    fn from(refusal: QueueRefusal) -> Self {
        refusal.message().into()
    }
}

impl LocalHandle {
    #[cfg(test)]
    fn idle_frame_buffer_capacity(&self) -> usize {
        self.0.idle_frame_buffer_capacity.load(Ordering::Acquire)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn start(
        spec: ProcessSpec,
        adapter: Box<dyn Adapter>,
        initial: Step,
        store: Store,
        session_id: Option<String>,
        notify: impl Fn(Update) + Send + Sync + 'static,
    ) -> Result<Self, String> {
        Self::start_inner(spec, adapter, initial, store, session_id, None, notify)
    }

    /// Retain an actual native holder after closing the fixture's local actor.
    /// Cleanup still requires the real holder protocol and receipt.
    #[cfg(any(test, feature = "test-support"))]
    pub fn fixture_retained_native_holder(
        &self,
        holder: super::native_holder::Holder,
        reason: String,
    ) {
        assert!(self.is_completed(), "fixture requires a closed actor");
        assert!(self.0.worker.lock().unwrap().is_none());
        let mut retained = self.0.retained_native.lock().unwrap();
        assert!(retained.is_none());
        *retained = Some(holder);
        *self.0.failure.lock().unwrap() = Some(reason);
        self.0.completed.store(false, Ordering::Release);
    }

    pub(crate) fn start_owned(
        spec: ProcessSpec,
        adapter: Box<dyn Adapter>,
        initial: Step,
        store: Store,
        source: super::Session,
        recovery_environment: BTreeMap<String, String>,
        upgrade_queue_budget: Option<UpgradeRestoreQueueBudget>,
        notify: impl Fn(Update) + Send + Sync + 'static,
    ) -> Result<Self, String> {
        let id = source.launch.session_id.clone();
        Self::start_inner(
            spec,
            adapter,
            initial,
            store,
            id,
            Some(NativeOwnership::New(
                Box::new(source),
                recovery_environment,
                upgrade_queue_budget,
            )),
            notify,
        )
    }

    pub(crate) fn start_adopted(
        mut spec: ProcessSpec,
        adapter: Box<dyn Adapter>,
        initial: Step,
        store: Store,
        recovery: super::native_holder::Recovery,
        holder: super::native_holder::Holder,
        notify: impl Fn(Update) + Send + Sync + 'static,
    ) -> Result<Self, String> {
        let server = recovery
            .server_process
            .ok_or("Missing retained app-server process identity")?;
        spec.environment = recovery.execution_environment.0;
        Self::start_inner(
            spec,
            adapter,
            initial,
            store,
            recovery.confirmed_thread,
            Some(NativeOwnership::Adopted(Box::new(holder), server)),
            notify,
        )
    }

    fn start_inner(
        spec: ProcessSpec,
        adapter: Box<dyn Adapter>,
        initial: Step,
        store: Store,
        session_id: Option<String>,
        ownership: Option<NativeOwnership>,
        notify: impl Fn(Update) + Send + Sync + 'static,
    ) -> Result<Self, String> {
        Self::start_with_scope(
            spec,
            adapter,
            initial,
            store,
            session_id,
            ownership,
            None,
            None,
            Default::default(),
            notify,
        )
    }

    /// The helper captures its immutable physical account before spawning.
    /// `notify` also receives the conversation the provider had confirmed
    /// when it published each update. A frame's confirmation is installed
    /// before the outcomes it settles are published.
    pub(super) fn start_retained(
        mut spec: ProcessSpec,
        adapter: Box<dyn Adapter>,
        initial: Step,
        mut store: Store,
        source: super::Session,
        notify: impl Fn(Update, Option<String>) + Send + Sync + 'static,
        observer: RetainedObserver,
    ) -> Result<Self, String> {
        if source.launch.provider != crate::agent::Provider::Claude {
            return Err("Retained stream actors require Claude".into());
        }
        let scope = crate::account::scope::LaunchAccountScope::resolve(
            source.launch.provider,
            &spec.working_directory,
            &spec.arguments,
            |name| spec.environment.get(name).map(std::ffi::OsString::from),
        )?;
        super::protocol::claude::apply_spawn_attribution(&mut spec, store.retained_directory()?);
        let confirmed_session = Arc::new(Mutex::new(None));
        let followed = confirmed_session.clone();
        Self::start_with_scope(
            spec,
            adapter,
            initial,
            store,
            source.launch.session_id,
            None,
            Some(scope),
            Some(observer),
            confirmed_session,
            move |update| {
                let confirmed = followed.lock().unwrap_or_else(|p| p.into_inner()).clone();
                notify(update, confirmed)
            },
        )
    }

    fn start_with_scope(
        mut spec: ProcessSpec,
        adapter: Box<dyn Adapter>,
        initial: Step,
        mut store: Store,
        session_id: Option<String>,
        ownership: Option<NativeOwnership>,
        launch_account_scope: Option<crate::account::scope::LaunchAccountScope>,
        retained_observer: Option<RetainedObserver>,
        confirmed_session: Arc<Mutex<Option<String>>>,
        notify: impl Fn(Update) + Send + Sync + 'static,
    ) -> Result<Self, String> {
        spec.withhold_environment();
        // Compare the reconstructible launch context, before the daemon adds
        // its transient capability and matched CLI path. Never persist those
        // additions or weaken comparisons of the user's selected environment.
        let (recovery_environment, upgrade_queue_budget) = match &ownership {
            Some(NativeOwnership::New(_, environment, budget)) => {
                (environment.clone(), budget.clone())
            }
            _ => (spec.environment.clone(), None),
        };
        if !matches!(spec.transport, TransportSpec::History)
            && !matches!(&ownership, Some(NativeOwnership::Adopted(..)))
            && let Some(context) = &spec.execution
        {
            context.verify_directory(&spec.working_directory)?;
        }
        let mut owned_socket = None;
        if let TransportSpec::OwnedUnixWebSocket { socket } = &spec.transport {
            use std::os::unix::fs::DirBuilderExt;
            let directory = socket
                .parent()
                .ok_or("Provider socket needs a parent directory")?;
            // The allocation root under the daemon's runtime directory exists
            // only once a listener has been allocated there. Only the
            // conversation's own directory below it must be new or private.
            if let Some(root) = directory.parent() {
                std::fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(root)
                    .map_err(|error| {
                        format!(
                            "Cannot create provider socket directory {}: {error}",
                            root.display()
                        )
                    })?;
            }
            let created = std::fs::DirBuilder::new().mode(0o700).create(directory);
            if let Err(error) = created {
                use std::os::unix::fs::MetadataExt;
                let safe_existing = error.kind() == std::io::ErrorKind::AlreadyExists
                    && std::fs::symlink_metadata(directory).is_ok_and(|metadata| {
                        metadata.is_dir()
                            && metadata.uid() == unsafe { libc::geteuid() }
                            && metadata.mode() & 0o777 == 0o700
                    });
                if !safe_existing {
                    return Err(format!(
                        "Cannot create private provider socket directory: {error}"
                    ));
                }
            }
            if ownership.is_none() {
                owned_socket = Some(OwnedSocket(socket.clone()));
            }
        }
        let captured_scope = if let Some(scope) = &launch_account_scope {
            Ok(scope.clone())
        } else {
            let provider = match &ownership {
                Some(NativeOwnership::New(source, ..))
                    if matches!(
                        spec.transport,
                        TransportSpec::JsonLines | TransportSpec::OwnedUnixWebSocket { .. }
                    ) && (matches!(
                        source.launch.provider,
                        crate::agent::Provider::Muse | crate::agent::Provider::Antigravity
                    ) || (source.owns_codex_listener()
                        && matches!(spec.transport, TransportSpec::OwnedUnixWebSocket { .. }))
                        || source
                            .launch
                            .recipe
                            .environment
                            .get(crate::account::routing::AUTOMATIC_MARKER)
                            .map(String::as_str)
                            == Some("1")) =>
                {
                    Some(source.launch.provider)
                }
                _ => None,
            };
            provider
                .ok_or_else(|| "This local actor has no retained account scope".to_owned())
                .and_then(|provider| {
                    crate::account::scope::LaunchAccountScope::resolve(
                        provider,
                        &spec.working_directory,
                        &spec.arguments,
                        |name| spec.environment.get(name).map(std::ffi::OsString::from),
                    )
                })
        };
        let expected_native_peer = match &ownership {
            Some(NativeOwnership::Adopted(_, server)) => Some(server.clone()),
            _ => None,
        };
        let adopted_native = expected_native_peer.is_some();
        let native_installed = Arc::new(AtomicBool::new(false));
        #[cfg(target_os = "linux")]
        let native_exit_pending = Arc::new(AtomicBool::new(false));
        let provider_process = Arc::new(Mutex::new(None));
        let startup_lock_wait = Arc::new(AtomicU64::new(0));
        let startup_budget = StartupBudget::current();
        #[cfg(any(test, feature = "test-support"))]
        let idle_frame_buffer_capacity = Arc::new(AtomicUsize::new(usize::MAX));
        let native_holder = match ownership {
            Some(NativeOwnership::New(source, _, _))
                if matches!(spec.transport, TransportSpec::OwnedUnixWebSocket { .. }) =>
            {
                Some(super::native_holder::spawn(spec.clone(), *source)?)
            }
            Some(NativeOwnership::Adopted(holder, _)) => Some(*holder),
            _ => None,
        };
        // An adopted holder also attaches by WebSocket and owns its server.
        let shared_websocket = matches!(spec.transport, TransportSpec::UnixWebSocket { .. })
            && native_holder.is_none();
        let (wake, reader) = UnixStream::pair().map_err(|e| e.to_string())?;
        nonblocking(&wake)?;
        nonblocking(&reader)?;
        // Optional: without it a stopped command is reported at the next wake.
        let scope_wake = wake.try_clone().ok();
        let login_probe = captured_scope
            .as_ref()
            .ok()
            .filter(|scope| scope.provider == crate::agent::Provider::Antigravity)
            .and_then(|scope| login_probe::Probe::new(&spec, scope, &wake).ok());
        let (commands, incoming) = crossbeam_channel::bounded(64);
        let state = Arc::new(Mutex::new(Snapshot {
            session_id,
            ..Snapshot::default()
        }));
        let visible = Arc::new(AtomicBool::new(false));
        let observe_next = Arc::new(AtomicBool::new(true));
        let record_observer = spec.followed.then(|| Arc::new(AtomicBool::new(false)));
        let stop = Arc::new(AtomicBool::new(false));
        let completed = Arc::new(AtomicBool::new(false));
        let exited_recovery_queue = Arc::new(Mutex::new(None));
        let stopped_claude_settings = Arc::new(Mutex::new(None));
        let draining = Arc::new(AtomicBool::new(false));
        let failure = Arc::new(Mutex::new(None));
        let stopped_antigravity_policy = Arc::new(Mutex::new(None));
        let provider_policy = Arc::new(Mutex::new(ProviderPolicy::of(adapter.as_ref())));
        let cache_reader = store.reader();
        let mut receipt_retries = ReceiptRetries::default();
        receipt_retries.defer(std::mem::take(&mut store.startup_receipt_retries));
        let store = Arc::new(Mutex::new(store));
        let agent_addresses = AgentAddresses::default();
        let prompt_cache = PromptCache::default();
        let compaction_pending = Arc::new(AtomicBool::new(false));
        let courier_steerable = Arc::new(AtomicBool::new(false));
        let compaction_receipts = Arc::new(Mutex::new(CompactionReceipts::default()));
        let preserve_native = Arc::new(AtomicBool::new(false));
        let release_native = Arc::new(AtomicBool::new(false));
        let retain_cleanup_receipt = Arc::new(AtomicBool::new(false));
        let provider_parked = Arc::new(AtomicBool::new(false));
        let detached_work = Arc::new(DetachedDecision::default());
        let codex_parked_launch = captured_scope
            .as_ref()
            .ok()
            .filter(|scope| {
                cfg!(target_os = "linux")
                    && scope.provider == crate::agent::Provider::Codex
                    && native_holder.is_some()
            })
            .map(|scope| {
                super::native_holder::CodexParkedLaunch::capture(scope, &recovery_environment)
            });
        #[cfg(target_os = "macos")]
        let completed_descendants = Arc::new(Mutex::new(None));
        let detached_native = Arc::new(Mutex::new(None));
        let retained_native = Arc::new(Mutex::new(None));
        let notify: Arc<dyn Fn(Update) + Send + Sync> = Arc::new(notify);
        let inner = Arc::new(Inner {
            commands,
            wake: Mutex::new(wake),
            state: state.clone(),
            confirmed_session: confirmed_session.clone(),
            antigravity_transcript_home: adapter.antigravity_transcript_home(),
            agent_addresses: agent_addresses.clone(),
            prompt_cache: prompt_cache.clone(),
            compaction_pending: compaction_pending.clone(),
            courier_steerable: courier_steerable.clone(),
            compaction_receipts: compaction_receipts.clone(),
            visible: visible.clone(),
            observe_next: observe_next.clone(),
            record_observer: record_observer.clone(),
            stop: stop.clone(),
            completed: completed.clone(),
            exited_recovery_queue: exited_recovery_queue.clone(),
            stopped_claude_settings: stopped_claude_settings.clone(),
            draining: draining.clone(),
            failure: failure.clone(),
            worker: Mutex::new(None),
            store: store.clone(),
            cache_reader,
            notify: notify.clone(),
            execution_environment: crate::terminal_ipc::ChatExecutionEnvironment(
                spec.environment.clone(),
            ),
            recovery_environment,
            preserve_native: preserve_native.clone(),
            release_native: release_native.clone(),
            retain_cleanup_receipt: retain_cleanup_receipt.clone(),
            provider_parked: provider_parked.clone(),
            detached_work: detached_work.clone(),
            #[cfg(target_os = "macos")]
            completed_descendants: completed_descendants.clone(),
            #[cfg(target_os = "macos")]
            update_release: Mutex::new(None),
            detached_native: detached_native.clone(),
            retained_native: retained_native.clone(),
            native_installed: native_installed.clone(),
            #[cfg(target_os = "linux")]
            native_exit_pending: native_exit_pending.clone(),
            history_only: matches!(spec.transport, TransportSpec::History),
            provider_process: provider_process.clone(),
            provider_policy: provider_policy.clone(),
            stopped_antigravity_policy: stopped_antigravity_policy.clone(),
            startup_lock_wait: startup_lock_wait.clone(),
            launch_account_scope: captured_scope,
            #[cfg(any(test, feature = "test-support"))]
            idle_frame_buffer_capacity: idle_frame_buffer_capacity.clone(),
        });
        let launch_context = spec.execution.clone();
        let scoped_antigravity = crate::agent::Provider::from_program(&spec.program)
            == Some(crate::agent::Provider::Antigravity)
            && crate::agent::antigravity::selected_home(&spec.arguments)
                .is_ok_and(|home| home.is_some());
        let (begin, ready_to_begin) = crossbeam_channel::bounded(1);
        let (started, startup) = crossbeam_channel::bounded(1);
        let worker = thread::Builder::new()
            .name("cagents-chat".into())
            .spawn(move || {
                let _owned_socket = owned_socket;
                let mut actor = Actor {
                    restart: None,
                    launch_context: spec.execution.clone(),
                    launch_account_scope,
                    codex_parked_launch,
                    codex_parked_proof: None,
                    working_directory: spec.working_directory.clone(),
                    child: None,
                    native_holder,
                    startup_lock_wait,
                    upgrade_queue_budget,
                    reconnect_only_reported: false,
                    command_stops: 0,
                    expected_native_peer,
                    native_peer: None,
                    preserve_native: preserve_native.clone(),
                    native_installed: native_installed.clone(),
                    adapter,
                    provider_policy,
                    state,
                    confirmed_session,
                    agent_addresses,
                    prompt_cache,
                    compaction_pending,
                    courier_steerable,
                    compaction_receipts,
                    tracked_compaction: None,
                    messages: spec.messages.clone(),
                    receipt_retries,
                    store,
                    visible,
                    observe_next,
                    record_observer,
                    stop,
                    release_native: release_native.clone(),
                    detached_work: detached_work.clone(),
                    retain_cleanup_receipt: retain_cleanup_receipt.clone(),
                    provider_parked,
                    incoming,
                    wake: reader,
                    notify,
                    retained_observer,
                    resident_dirty: false,
                    followed_generation: spec.followed.then_some(0),
                    output: Vec::new(),
                    scanned: 0,
                    pending: VecDeque::new(),
                    first_model_reply: None,
                    prompt_reply: None,
                    courier_reply: None,
                    output_read: false,
                    stdout_reserve: None,
                    offset: 0,
                    queued: 0,
                    stderr: VecDeque::new(),
                    indices: BTreeMap::new(),
                    retired: Retired::default(),
                    retained: 0,
                    history_error: None,
                    login_recovery: None,
                    login_probe,
                    dirty: false,
                    activity: ActivityState::Idle,
                    ready: false,
                    prompt_available: false,
                    courier_available: false,
                    courier_steers: false,
                    attention: TurnAttention::default(),
                    execution: execution::Tracker::default(),
                    attention_baselined: false,
                    waiting_fingerprint: None,
                    published_schedule: Default::default(),
                    published_error: None,
                    last_present: Instant::now(),
                    first_frame: false,
                    stdout_noise: spec.stdout_noise,
                    started: Instant::now(),
                    startup: startup_budget,
                    write_started: None,
                    #[cfg(any(test, feature = "test-support"))]
                    idle_frame_buffer_capacity,
                };
                let result = {
                    let _recovered = crate::instance::recovered_panic_scope();
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        ready_to_begin
                            .recv()
                            .map_err(|_| "Provider startup was cancelled".to_string())?;
                        if actor.stop.load(Ordering::Acquire) {
                            let _ = started.send(Err("Provider startup was cancelled".to_string()));
                            return Ok(());
                        }
                        // A restart in a new permission mode spawns again.
                        let respawn_wake = scope_wake.as_ref().and_then(|wake| wake.try_clone().ok());
                        let child = if actor.native_holder.is_some() {
                            Ok(None)
                        } else {
                            spawn_provider(
                                &spec,
                                &actor.stop,
                                scope_wake,
                                actor.adapter.needs_private_temp(),
                            )
                        };
                        let child = child.and_then(|child| {
                            if let Some(child) = &child {
                                *provider_process.lock().unwrap_or_else(|p| p.into_inner()) = Some(
                                    crate::daemon::holder_registry::Process::read(
                                        child.child.id() as i32
                                    )
                                    .map_err(|error| error.to_string())?,
                                );
                            }
                            Ok(child)
                        });
                        let _ = started.send(child.as_ref().map(|_| ()).map_err(Clone::clone));
                        actor.child = child?;
                        match spec.transport {
                            TransportSpec::History => {
                                #[cfg(any(test, feature = "test-support"))]
                                await_history_release(&spec.working_directory);
                                actor.run_history(initial)
                            }
                            TransportSpec::JsonLines => {
                                let mut spec = spec.clone();
                                let mut initial = initial;
                                loop {
                                    actor.run(initial)?;
                                    let Some(restart) = actor.restart.take() else {
                                        break Ok(());
                                    };
                                    initial = actor.restart_provider(
                                        &mut spec,
                                        restart,
                                        respawn_wake
                                            .as_ref()
                                            .and_then(|wake| wake.try_clone().ok()),
                                        &provider_process,
                                    )?;
                                }
                            }
                            TransportSpec::UnixWebSocket {
                                socket,
                                device,
                                inode,
                            } => actor.run_websocket(initial, &socket, device, inode),
                            TransportSpec::OwnedUnixWebSocket { socket } => {
                                actor.run_launched_websocket(initial, &socket)
                            }
                        }
                    }))
                }
                .unwrap_or_else(|_| {
                    Err("Native chat worker panicked; exact provider state is unconfirmed".into())
                });
                // The actor has stopped answering commands, yet teardown below can
                // take seconds. Reject commands now so a caller is told the provider
                // exited instead of waiting out an acknowledgement nobody will send.
                let cancelled = actor.stop.load(Ordering::Acquire);
                draining.store(true, Ordering::Release);
                let result = if !cancelled
                    && actor.native_holder.as_ref().is_some_and(Holder::memory_exit)
                {
                    let detail = result
                        .as_ref()
                        .err()
                        .map_or("The Codex app-server exited.", String::as_str);
                    Err(memory_exit_report(
                        crate::daemon::process_scope::Killer::Oomd,
                        false,
                        detail,
                    ))
                } else {
                    result
                };
                let unexpected_loss = result.is_err() && !cancelled;
                // Only a run that ended in order left its output consistent,
                // and only a courier still waiting needs what followed it.
                // Anything else lets go of the pipe, so a provider that keeps
                // writing as it closes is not held up by an unread reader.
                let read_late_output =
                    result.is_ok() && actor.courier_reply.is_some() && !actor.output_read;
                if !read_late_output {
                    actor.stdout_reserve = None;
                }
                let preserve_holder = actor
                    .native_holder
                    .as_ref()
                    .is_some_and(|holder| holder.is_durable())
                    && ((preserve_native.load(Ordering::Acquire)
                        || (unexpected_loss && native_installed.load(Ordering::Acquire)))
                        && !release_native.load(Ordering::Acquire)
                        || (adopted_native && !native_installed.load(Ordering::Acquire)));
                #[cfg(target_os = "linux")]
                let abandoned_holder = preserve_holder
                    && unexpected_loss
                    && native_installed.load(Ordering::Acquire)
                    && !preserve_native.load(Ordering::Acquire)
                    && actor.native_holder.as_mut().is_some_and(|holder| {
                        matches!(holder.retire_after_transport_loss(), Ok(NativeExit::Exited))
                    });
                #[cfg(target_os = "macos")]
                let abandoned_holder = false;
                let preserve_holder = preserve_holder && !abandoned_holder;
                if let Err(error) = result {
                    // A lost local actor does not prove that the retained
                    // provider turn failed. Recovery must obtain its outcome.
                    let attention = (!actor.attention.settled && !preserve_holder).then(|| {
                        crate::notifications::Evidence {
                            key: actor.attention.key.clone(),
                            kind: crate::notifications::Kind::Interrupted,
                        }
                    });
                    let stderr = String::from_utf8_lossy(actor.stderr.make_contiguous());
                    let unsupported = scoped_antigravity
                        && (crate::agent::antigravity::rejects_home_option(&stderr)
                            || crate::agent::antigravity::rejects_home_option(&error));
                    let error = if unsupported {
                        crate::agent::antigravity::ACCOUNT_HOME_UNSUPPORTED.to_owned()
                    } else {
                        error
                    };
                    *failure.lock().unwrap_or_else(|p| p.into_inner()) = Some(error.clone());
                    let message = if unsupported || stderr.is_empty() {
                        error
                    } else {
                        format!("{error}\nProvider stderr (last 16 KiB): {stderr}")
                    };
                    actor.apply(Event::Error {
                        message,
                        fatal: true,
                    });
                    // Publish the bounded diagnosis before attention samples
                    // it, while keeping retained native outcomes unconfirmed.
                    if let Some(evidence) = attention {
                        actor.publish_current_attention(evidence);
                    }
                }
                let had_native_holder = actor.native_holder.is_some();
                let had_provider = actor.child.is_some() || had_native_holder;
                let mut direct_closed = true;
                let exit = actor.child.as_mut().and_then(|child| {
                    let exit = child.observed_exit_status().ok().flatten();
                    #[cfg(target_os = "linux")]
                    {
                        child.stop_detached = detached_work.get() == Some(DetachedWork::Stop);
                    }
                    #[cfg(target_os = "macos")]
                    {
                        if let Some(disposition) = detached_work.get() {
                            child.stop_detached = disposition == DetachedWork::Stop;
                        }
                    }
                    let result = child.terminate();
                    #[cfg(target_os = "macos")]
                    if child.terminated
                        && let Some(mut tracker) = child.descendants.take()
                    {
                        if result.is_err() {
                            tracker.mark_incomplete();
                        }
                        *completed_descendants
                            .lock()
                            .unwrap_or_else(|p| p.into_inner()) = Some(tracker);
                    }
                    if child.force_stopped == Some(true) {
                        detached_work.force_stopped();
                    }
                    if let Err(error) = result {
                        direct_closed = false;
                        *failure.lock().unwrap_or_else(|p| p.into_inner()) =
                            Some(format!("Provider cleanup is unconfirmed: {error}"));
                    }
                    exit
                });
                let native_closed = if let Some(mut holder) = actor.native_holder.take() {
                    if abandoned_holder {
                        true
                    } else if preserve_holder {
                        *detached_native.lock().unwrap_or_else(|p| p.into_inner()) =
                            Some(holder.preserve());
                        true
                    } else if let Err(error) = detached_work.close_holder(
                        &mut holder,
                        retain_cleanup_receipt.load(Ordering::Acquire),
                        actor.codex_parked_proof.as_ref(),
                    ) {
                        *failure.lock().unwrap_or_else(|p| p.into_inner()) = Some(error);
                        *retained_native.lock().unwrap_or_else(|p| p.into_inner()) = Some(holder);
                        false
                    } else {
                        true
                    }
                } else {
                    true
                };
                let closed = had_provider
                    && direct_closed
                    && native_closed
                    && !preserve_holder
                    && !shared_websocket;
                let parked = direct_closed
                    && native_closed
                    && actor.provider_parked.load(Ordering::Acquire);
                // A provider cagents closed may have started the courier's
                // message just before it went: what it wrote last says, and
                // applying it answers the courier as any frame would. Applied
                // before the exit's cleanup, which then covers it too.
                if read_late_output && closed {
                    actor.read_remaining_output();
                }
                actor.stdout_reserve = None;
                #[cfg(target_os = "linux")]
                let deferred_native_exit = (preserve_holder || !native_closed)
                    && !actor.stop.load(Ordering::Acquire)
                    && !preserve_native.load(Ordering::Acquire);
                #[cfg(target_os = "linux")]
                native_exit_pending.store(deferred_native_exit, Ordering::Release);
                actor.settle_compaction(if shared_websocket || preserve_holder || !direct_closed || !native_closed {
                    crate::agent_execution::CompactionOutcome::Unconfirmed(
                        "The connection to the original provider closed before compaction was confirmed".into(),
                    )
                } else {
                    crate::agent_execution::CompactionOutcome::Failed(
                        "The provider exited before confirming compaction".into(),
                    )
                });
                if !preserve_holder {
                    // A shared server can keep working after this socket closes.
                    // Keep its last reported transcript and file-edit statuses.
                    if !shared_websocket
                        && let Err(error) = actor
                            .store
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .stop_running_steps()
                    {
                        tracing::warn!(%error, "steps left running could not be marked stopped");
                    }
                    let mut state = actor.state.lock().unwrap_or_else(|p| p.into_inner());
                    // A timed park keeps the issued descriptor that identifies
                    // the pane's conversation when it attaches to the stopped actor.
                    if had_native_holder && native_closed && !parked {
                        state.native_continuity = super::NativeContinuity::ReconnectOnly;
                    }
                    stop_snapshot_subagents(&mut state);
                    if !shared_websocket {
                        stop_snapshot_steps(&mut state);
                    }
                }
                // Publish the adapter's exact final input before any exit
                // notification lets a reader fetch it. A detached or
                // unproved process might still consume its own queue.
                if had_provider && direct_closed && native_closed && !preserve_holder {
                    actor.recover_exited_queue(&exited_recovery_queue);
                    *stopped_claude_settings.lock().unwrap_or_else(|p| p.into_inner()) =
                        actor.adapter.stopped_claude_settings();
                }
                if let Some(reply) = actor.courier_reply.take() {
                    let outcome = actor.adapter.take_courier_steer().unwrap_or_else(|| {
                        Err(
                            if closed
                                && actor.output_read
                                && actor.adapter.courier_steer_unrun_at_close()
                            {
                                // The provider is gone and said everything
                                // it did: it never started the message.
                                Rejection::Refused(
                                    "The provider closed before it started the message".into(),
                                )
                            } else {
                                // The steer was written, so the provider may
                                // have taken it: a message reaches a
                                // conversation at most once.
                                Rejection::Unacknowledged(
                                    "The provider closed before it said whether it took the message"
                                        .into(),
                                )
                            },
                        )
                    });
                    let _ = reply.send(outcome);
                }
                // A provider can exit before the normal retry deadline.
                actor.finish_receipt_retries();
                if parked {
                    actor.state.lock().unwrap_or_else(|p| p.into_inner()).provider_parked = true;
                }
                actor.apply(Event::Exited {
                    code: exit.and_then(|status| status.code()),
                });
                let usage = actor
                    .state
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .usage
                    .clone();
                let without_usage = actor.adapter.execution_without_usage_at_exit();
                for (run, update) in actor.execution.ended(cancelled, exit, usage, without_usage) {
                    (actor.notify)(Update::Execution { run, update });
                }
                actor.publish_activity();
                *stopped_antigravity_policy.lock().unwrap_or_else(|p| p.into_inner()) =
                    actor.adapter.stopped_antigravity_policy();
                completed.store(native_closed && direct_closed, Ordering::Release);
                if native_closed && direct_closed {
                    // Completion can leave a detached daemon with no other
                    // event. Publish once after the ownership flag, even when
                    // its hidden observation was already consumed. Reuse the
                    // existing helper-compatible metadata notification.
                    actor.observe_next.store(true, Ordering::Release);
                }
                actor.observe_update();
                if actor.visible.load(Ordering::Acquire) {
                    (actor.notify)(Update::Presentation);
                }
                #[cfg(target_os = "linux")]
                if deferred_native_exit {
                    crate::daemon::wake();
                }
            })
            .map_err(|e| e.to_string())?;
        *inner.worker.lock().unwrap_or_else(|p| p.into_inner()) = Some(worker);
        let handle = Self(inner);
        if !adopted_native && let Some(context) = &launch_context {
            context.claim_owner(Arc::new(handle.clone()));
        }
        // No child can exist before its exact actor cleanup capability and
        // join handle are installed. Close joins this worker even if startup
        // races cancellation, so an expired wait cannot permit a late spawn.
        let _ = begin.send(());
        match startup.recv_timeout(IO_TIMEOUT) {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                use super::protocol::LaunchCleanup;
                if handle.cleanup().is_ok() || launch_context.is_some() {
                    return Err(error);
                }
                // Interactive launches have no execution journal. Preserve
                // their exact actor for host publication if cleanup is unknown.
            }
            Err(error) if launch_context.is_some() => {
                return Err(format!(
                    "Provider startup did not finish: {error}; its exact cleanup owner is retained"
                ));
            }
            Err(_) => {} // The host publishes the still-owned interactive actor.
        }
        Ok(handle)
    }
    pub(super) fn pinned_launch_directory(
        &self,
    ) -> Result<
        (
            crate::agent_execution::DirectoryIdentity,
            Arc<std::fs::File>,
        ),
        String,
    > {
        let (reply, response) = crossbeam_channel::bounded(1);
        let _acknowledgement = self.enqueue_actor(ActorCommand::PinnedLaunchDirectory(reply))?;
        response
            .recv_timeout(Duration::from_secs(5))
            .map_err(|_| "Provider launch-directory owner did not respond".to_owned())?
    }
    pub(super) fn provider_process(&self) -> Option<crate::daemon::holder_registry::Process> {
        self.0
            .provider_process
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }
    pub(super) fn launch_account_scope(
        &self,
    ) -> Result<&crate::account::scope::LaunchAccountScope, &str> {
        self.0.launch_account_scope.as_ref().map_err(String::as_str)
    }
    /// Queue admission is bounded; only the helper owns waiting and receipts.
    pub(super) fn enqueue_actor(
        &self,
        command: ActorCommand,
    ) -> Result<crossbeam_channel::Receiver<Result<(), Rejection>>, QueueRefusal> {
        if self.is_completed()
            || self.0.draining.load(Ordering::Acquire)
            || self.0.stop.load(Ordering::Acquire)
        {
            return Err(QueueRefusal::Closed);
        }
        let (reply, response) = crossbeam_channel::bounded(1);
        self.0
            .commands
            .try_send(CommandRequest::Actor(command, reply))
            .map_err(|error| match error {
                crossbeam_channel::TrySendError::Full(_) => QueueRefusal::Full,
                crossbeam_channel::TrySendError::Disconnected(_) => QueueRefusal::Closed,
            })?;
        self.wake();
        Ok(response)
    }

    #[cfg(test)]
    pub fn command(&self, command: Command) -> Result<(), String> {
        self.submit_command(None, command, false)
            .map_err(String::from)
    }

    pub(crate) fn try_command(&self, command: Command) -> Result<(), Rejection> {
        self.submit_command(None, command, false)
    }
    /// Rechecks courier eligibility on the actor, immediately before preparing
    /// the prompt. A caller's earlier idle observation is only a hint. Refusal
    /// permits retry; an unacknowledged command may already have run.
    pub(crate) fn try_courier_prompt(
        &self,
        text: String,
        entry: CourierEntry,
    ) -> Result<(), Rejection> {
        let began = Instant::now();
        self.begin_courier_prompt(text, entry, COMMAND_ACKNOWLEDGEMENT)?
            .within(COMMAND_ACKNOWLEDGEMENT.saturating_sub(began.elapsed()))
            .unwrap_or_else(|| Err(unacknowledged_command()))
    }
    /// Gives the courier's prompt to the actor, returning once the actor has
    /// answered it or, for a steer whose provider answers later, written it,
    /// or once `wait` has passed: the answer still comes, for the courier to
    /// take later.
    pub(crate) fn begin_courier_prompt(
        &self,
        text: String,
        entry: CourierEntry,
        wait: Duration,
    ) -> Result<CourierAnswer, Rejection> {
        let (written, deferred) = crossbeam_channel::bounded(1);
        let reply = self.enqueue_actor_command(ActorCommand::CourierPrompt {
            text,
            entry,
            written: Some(written),
        })?;
        // An answer is sent before the command, and with it `written`, is
        // dropped, so either way the answer is in hand if there is one.
        crossbeam_channel::select! {
            recv(reply) -> outcome => Ok(CourierAnswer::answered(
                outcome.unwrap_or_else(|_| Err(unacknowledged_command())),
            )),
            recv(deferred) -> _ => Ok(CourierAnswer::pending(reply, true)),
            // A prompt the actor has yet to reach still gets its answer.
            default(wait) => Ok(CourierAnswer::pending(reply, false)),
        }
    }

    pub(crate) fn try_idle_compact(&self, request: Option<uuid::Uuid>) -> Result<(), Rejection> {
        self.submit_actor_command(ActorCommand::IdleCompact(request))
    }

    pub(crate) fn compaction_outcome(
        &self,
        request: uuid::Uuid,
    ) -> Option<crate::agent_execution::CompactionOutcome> {
        self.0
            .compaction_receipts
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .outcomes
            .iter()
            .find(|(id, _)| *id == request)
            .map(|(_, outcome)| outcome.clone())
    }

    pub(crate) fn compact_support(&self) -> Option<bool> {
        let state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
        state.ready.then_some(state.capabilities.compact)
    }

    pub(crate) fn command_for_run(
        &self,
        run: crate::model::RunId,
        command: Command,
    ) -> Result<(), Rejection> {
        self.submit_command(Some(run), command, false)
    }

    /// Resolve only a current refusal, checked by the provider actor itself.
    pub(crate) fn decline_answer(&self, command: Command) -> Result<(), String> {
        self.submit_command(None, command, true)
            .map_err(String::from)
    }

    /// Answers in the person's place only while the exact request is still
    /// pending, checked by the provider actor itself, in the same order as
    /// the person's own answers.
    #[cfg(test)]
    pub(crate) fn answer_reviewed(
        &self,
        review: crate::chat::ReviewedAnswer,
    ) -> Result<(), Rejection> {
        self.enqueue_reviewed(review)?()
    }

    fn enqueue_reviewed(
        &self,
        review: crate::chat::ReviewedAnswer,
    ) -> Result<impl FnOnce() -> Result<(), Rejection> + use<>, Rejection> {
        if !review.is_consistent() {
            return Err(Rejection::Refused(
                "A reviewed answer must answer its own request".into(),
            ));
        }
        let reply = self.enqueue_actor_command(ActorCommand::Reviewed(Box::new(review)))?;
        Ok(move || {
            reply
                .recv_timeout(COMMAND_ACKNOWLEDGEMENT)
                .map_err(|_| unacknowledged_command())?
        })
    }

    /// Answers a request the person read outside the conversation only
    /// while it is still pending exactly as they read it, checked by the
    /// provider actor itself, in the same order as every other answer.
    pub(crate) fn answer_pending(
        &self,
        answer: crate::chat::PendingAnswer,
    ) -> Result<(), Rejection> {
        if !answer.is_consistent() {
            return Err(Rejection::Refused(
                "An answer must answer its own request".into(),
            ));
        }
        self.submit_actor_command(ActorCommand::Pending(Box::new(answer)))
    }

    fn submit_command(
        &self,
        run: Option<crate::model::RunId>,
        command: Command,
        decline_only: bool,
    ) -> Result<(), Rejection> {
        if matches!(
            &command,
            Command::LoadFileChanges { .. }
                | Command::LoadFileChangePatches { .. }
                | Command::ReadTextCopy { .. }
        ) {
            return Err(Rejection::Refused(
                "File cache reads require a requester-specific reply".into(),
            ));
        }
        // `completed` is published only once teardown finished; `draining` the moment
        // the actor stopped consuming its command channel.
        let exiting = self.is_completed() || self.0.draining.load(Ordering::Acquire);
        if exiting
            && matches!(
                command,
                Command::LoadEarlier | Command::LoadLater | Command::Refresh | Command::Seek { .. }
            )
        {
            let outcome = page_command(&self.0.store, &command).map_err(Rejection::Refused)?;
            if command == Command::LoadEarlier && outcome == store::PageResult::AskProvider {
                return Err(Rejection::Refused("Earlier cached history is exhausted; the exited provider must be explicitly resumed to load more".into()));
            }
            self.0
                .state
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .generation += 1;
            if self.0.visible.load(Ordering::Acquire) {
                (self.0.notify)(Update::Presentation);
            }
            return Ok(());
        }
        self.submit_actor_command(ActorCommand::Provider {
            run,
            command,
            decline_only,
        })
    }

    fn deliver<F: FnOnce(bool)>(
        &self,
        deliveries: &Deliveries,
        chat: crate::model::TerminalId,
        command: Command,
        key: DeliveryKey,
        begin_work: impl FnOnce() -> Result<F, Rejection>,
    ) -> Result<(), Rejection> {
        deliveries.deliver_observed(
            chat,
            key,
            COMMAND_ACKNOWLEDGEMENT,
            unacknowledged_command,
            || {
                let (reply, settled) = match begin_work() {
                    Ok(settled) => (
                        self.enqueue_actor_command(ActorCommand::Provider {
                            run: None,
                            command,
                            decline_only: false,
                        }),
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

    fn submit_actor_command(&self, command: ActorCommand) -> Result<(), Rejection> {
        self.enqueue_actor_command(command)?
            .recv_timeout(COMMAND_ACKNOWLEDGEMENT)
            .map_err(|_| unacknowledged_command())?
    }

    fn enqueue_actor_command(&self, command: ActorCommand) -> Result<delivery::Reply, Rejection> {
        if self.is_completed() || self.0.draining.load(Ordering::Acquire) {
            return Err(Rejection::Refused(
                "Provider process exited; explicitly recover the exact session".into(),
            ));
        }
        if self.0.stop.load(Ordering::Acquire) {
            return Err(Rejection::Refused("Chat is closing".into()));
        }
        let (reply, response) = crossbeam_channel::bounded(1);
        self.0
            .commands
            .try_send(CommandRequest::Actor(command, reply))
            .map_err(|error| {
                let refusal = if error.is_full() {
                    QueueRefusal::Full
                } else {
                    QueueRefusal::Closed
                };
                Rejection::Refused(refusal.into())
            })?;
        self.wake();
        Ok(response)
    }
    fn accepts_ownership_commands(&self) -> bool {
        !self.is_completed()
            && !self.0.draining.load(Ordering::Acquire)
            && !self.0.stop.load(Ordering::Acquire)
    }

    fn enqueue_ownership_request(&self, request: CommandRequest) -> Result<(), String> {
        if !self.accepts_ownership_commands() {
            return Err("The provider actor is no longer accepting ownership commands".into());
        }
        self.0
            .commands
            .try_send(request)
            .map_err(|error| format!("Chat command queue unavailable: {error}"))?;
        self.wake();
        Ok(())
    }

    fn ownership_command(&self, command: ActorCommand) -> Result<(), String> {
        let (reply, response) = crossbeam_channel::bounded(1);
        self.enqueue_ownership_request(CommandRequest::Actor(command, reply))?;
        response
            .recv_timeout(OWNERSHIP_ACKNOWLEDGEMENT)
            .map_err(|_| "Provider ownership command acknowledgement timed out".to_string())?
            .map_err(String::from)
    }

    fn claim_idle_close(&self, generation: u64, mode: IdleClose) -> Result<bool, String> {
        let (reply, response) = crossbeam_channel::bounded(1);
        let acknowledgement = Arc::new(Mutex::new(()));
        let deadline = Instant::now() + OWNERSHIP_ACKNOWLEDGEMENT;
        self.enqueue_ownership_request(CommandRequest::CloseIfIdle(IdleCloseRequest {
            generation,
            mode,
            reply,
            deadline,
            acknowledgement: acknowledgement.clone(),
        }))?;
        match response.recv_deadline(deadline) {
            Ok(result) => result.map_err(String::from),
            Err(error) => {
                let _guard = acknowledgement.lock().unwrap_or_else(|p| p.into_inner());
                // A decision can arrive as the timed receive expires. Take it
                // here or disconnect the reply before the actor can send it.
                let result = response.try_recv();
                drop(response);
                result
                    .map_err(|_| format!("Provider idle close was not acknowledged: {error}"))?
                    .map_err(String::from)
            }
        }
    }

    /// False proves the actor was idle but its generation changed. No close
    /// occurred; the caller may take a new snapshot and retry its exact owner.
    /// Nonidle state and uncertain acknowledgement remain errors.
    pub(crate) fn try_close_if_idle(&self, generation: u64) -> Result<bool, String> {
        if !self.claim_idle_close(generation, IdleClose::Default)? {
            return Ok(false);
        }
        self.close()?;
        Ok(true)
    }

    /// As [`Self::try_close_if_idle`], with `detached` deciding what the
    /// provider leaves running, and refused while it reports live background
    /// tasks. The actor decides in the step that grants the close, so a
    /// refused, stale or unacknowledged claim decides nothing, and teardown,
    /// which may begin at once, finds the decision made.
    pub(crate) fn try_stop_if_idle(
        &self,
        generation: u64,
        detached: DetachedWork,
    ) -> Result<bool, String> {
        if !self.claim_idle_close(generation, IdleClose::Capacity(detached))? {
            return Ok(false);
        }
        self.close()?;
        Ok(true)
    }

    fn try_retire_idle_provider(
        &self,
        generation: u64,
        detached: DetachedWork,
    ) -> Result<bool, String> {
        let expires_at = crate::process::clock::since_boot().map_err(|error| error.to_string())?
            + OWNERSHIP_ACKNOWLEDGEMENT;
        if !self.claim_idle_close(
            generation,
            IdleClose::Retirement {
                detached,
                expires_at,
            },
        )? {
            return Ok(false);
        }
        self.close()?;
        Ok(true)
    }

    pub(crate) fn close_if_idle_for_resume(
        &self,
        generation: u64,
        detached: DetachedWork,
    ) -> Result<(), String> {
        if !self.try_close_if_idle_for_resume(generation, detached)? {
            return Err(IDLE_CLOSE_CHANGED.into());
        }
        Ok(())
    }

    /// As [`Self::close_if_idle_for_resume`], with false proving the actor
    /// was idle at a newer generation and nothing closed, as
    /// [`Self::try_close_if_idle`] reports it.
    pub(crate) fn try_close_if_idle_for_resume(
        &self,
        generation: u64,
        detached: DetachedWork,
    ) -> Result<bool, String> {
        if !self.claim_idle_close(generation, IdleClose::AccountSwitch(detached))? {
            return Ok(false);
        }
        self.close()?;
        Ok(true)
    }

    /// Checks readiness on the actor after all previously queued commands.
    /// The caller must hold the host's exclusive control gate until checkpoint
    /// preparation finishes: a snapshot alone cannot fence a command whose
    /// caller timed out while the actor was still admitting it.
    /// This barrier neither interrupts nor stops the provider.
    pub(crate) fn check_update_readiness(&self) -> Result<UpdateReadiness, String> {
        let (reply, response) = crossbeam_channel::bounded(1);
        self.ownership_command(ActorCommand::CheckUpdateReadiness(reply))?;
        response
            .try_recv()
            .map_err(|error| format!("Provider update readiness was not acknowledged: {error}"))
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn verify_update_release(&self) -> Result<(), String> {
        self.ownership_command(ActorCommand::VerifyUpdateRelease)
    }

    /// Ask the holder whether preparing could release its app-server, to
    /// read its answer with [`UpdateRelease::refusal`]. `None` when the
    /// actor accepts no command. A question still unanswered is asked once,
    /// so a review polling a stuck actor never fills its command queue.
    #[cfg(target_os = "macos")]
    pub(crate) fn ask_update_release(&self) -> Option<UpdateRelease> {
        if !self.accepts_ownership_commands() {
            return None;
        }
        let mut pending = self
            .0
            .update_release
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        // A question still unanswered keeps its sender; an answered one
        // has its answer waiting, which this poll takes.
        if let Some(response) = pending.take() {
            match response.try_recv() {
                Ok(answer) => return Some(UpdateRelease::Answered(answer)),
                Err(crossbeam_channel::TryRecvError::Empty) => {
                    *pending = Some(response.clone());
                    return Some(UpdateRelease::Pending(response));
                }
                Err(crossbeam_channel::TryRecvError::Disconnected) => {}
            }
        }
        let (reply, response) = crossbeam_channel::bounded(1);
        self.0
            .commands
            .try_send(CommandRequest::Actor(
                ActorCommand::VerifyUpdateRelease,
                reply,
            ))
            .ok()?;
        self.wake();
        *pending = Some(response.clone());
        Some(UpdateRelease::Pending(response))
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn commit_update_release(&self) {
        self.0.detached_work.commit_update_release();
    }

    pub(crate) fn interrupt_owned(
        &self,
        run: Option<crate::model::RunId>,
        including_subagents: bool,
    ) -> Result<(), String> {
        self.ownership_command(ActorCommand::Interrupt {
            run,
            including_subagents,
        })
    }

    fn interrupt_turn(&self, generation: u64) -> Result<(), String> {
        self.ownership_command(ActorCommand::InterruptTurn { generation })
    }

    fn wake(&self) {
        let _ = self
            .0
            .wake
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .write(&[1]);
    }
    pub(crate) fn update_native_source(
        &self,
        source: super::Session,
        execution_console: Option<crate::model::LaunchRecipe>,
        paired_holder: Option<crate::terminal::holder::Record>,
    ) -> Result<(), String> {
        if !matches!(
            self.native_continuity(),
            super::NativeContinuity::Durable { .. }
        ) {
            return Ok(());
        }
        let (reply, response) = crossbeam_channel::bounded(1);
        self.0
            .commands
            .try_send(CommandRequest::Actor(
                ActorCommand::UpdateSource(Box::new(SourceUpdate {
                    source,
                    execution_console,
                    paired_holder,
                })),
                reply,
            ))
            .map_err(|error| format!("Native ownership queue unavailable: {error}"))?;
        self.wake();
        response
            .recv_timeout(Duration::from_secs(10))
            .map_err(|_| {
                "Native ownership acknowledgement timed out; retain the previous descriptor"
                    .to_string()
            })?
            .map_err(String::from)
    }
    pub fn set_visible(&self, visible: bool) {
        self.0.visible.store(visible, Ordering::Release);
        self.wake();
    }
    /// Rearm provider observation and return its current semantic boundary.
    /// Lock only resident metadata; never hydrate or clone the transcript.
    pub(crate) fn observe_next_update(&self) -> u64 {
        let state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
        self.0.observe_next.store(true, Ordering::Release);
        state.generation
    }
    pub(crate) fn file_query(
        &self,
        command: &Command,
    ) -> Result<Option<super::FileChangeReply>, String> {
        self.0.cache_reader.file_query(command)
    }
    /// A diagnostic backing may need to clear itself on failure. Its
    /// caller must let that read run with the owning store.
    fn read_text_copy(
        &self,
        source: &super::TextCopySource,
        offset: u64,
    ) -> Option<Result<super::TextCopyPage, String>> {
        match &source.scope {
            super::TextCopyScope::Conversation => {
                Some(self.0.cache_reader.text_copy(source, offset))
            }
            super::TextCopyScope::Subagent { id } => {
                let state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
                if diagnostic_copy_item(&state, id, source).is_some() {
                    return None;
                }
                Some(child_text_copy::read(&state, source, offset))
            }
        }
    }

    pub(crate) fn text_copy(
        &self,
        source: &super::TextCopySource,
        offset: u64,
    ) -> Result<super::TextCopyPage, String> {
        if let Some(page) = self.read_text_copy(source, offset) {
            return page;
        }
        let super::TextCopyScope::Subagent { id } = &source.scope else {
            return Err(super::TEXT_COPY_UNAVAILABLE.into());
        };
        // Recheck under the store-before-state lock order after taking the
        // writer lock. A removed or rewritten child grants no disk access.
        let mut store = self.0.store.lock().unwrap_or_else(|p| p.into_inner());
        let state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
        let Some(item) = diagnostic_copy_item(&state, id, source) else {
            return child_text_copy::read(&state, source, offset);
        };
        let item = item.id.clone();
        drop(state);
        let result = store.diagnostics.read(id, &item, source, offset);
        if result.is_err() && store.diagnostics.is_empty() {
            let mut state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
            store.diagnostics.publish(&mut state);
            state.generation = state.generation.saturating_add(1);
        }
        result
    }
    /// Resident provider usage only: never opens the transcript store.
    pub(crate) fn usage(&self) -> super::Usage {
        self.0
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .usage
            .clone()
    }
    /// The provider-confirmed permission mode, without publishing a snapshot.
    pub(crate) fn permission_mode(&self) -> Option<String> {
        self.0
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .permission_mode
            .clone()
    }
    /// Bounded resident metadata only; never reads or hydrates transcript pages.
    #[cfg(test)]
    pub(crate) fn notification_content(
        &self,
        kind: crate::notifications::Kind,
    ) -> crate::notifications::Content {
        let state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
        super::notification::notification_content(&state, kind)
    }
    /// The items changed since the last call, whole, for a reader that
    /// follows the conversation without presenting it; `again` names items
    /// to serve once more. See [`store::Unread`].
    pub fn unread(&self, again: &[String]) -> Result<(store::Unread, bool), String> {
        // Arm before reading, so a write racing this read still signals.
        if let Some(observer) = &self.0.record_observer {
            observer.store(true, Ordering::Release);
        }
        let mut store = self.0.store.lock().unwrap_or_else(|p| p.into_inner());
        let unread = store.unread(again)?;
        let busy = self.0.state.lock().unwrap_or_else(|p| p.into_inner()).busy;
        Ok((unread, busy))
    }
    /// What the leading pending request asks ([`crate::chat::leading_request`]),
    /// in a line, with one-tap answers as the provider reads each action,
    /// kept while it waits.
    pub(crate) fn request_summary(
        &self,
        directory: Option<&std::path::Path>,
    ) -> Option<crate::chat::RequestSummary> {
        let state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
        let request = crate::chat::leading_request(&state.requests)?;
        request.summary(directory, state.request_readings.get(&request.id))
    }
    /// How the provider read `action` of the pending request `request_id`
    /// when it asked it.
    pub(crate) fn plain_answer(
        &self,
        request_id: &str,
        action: &str,
    ) -> Option<crate::chat::PlainAnswer> {
        let state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
        state
            .request_readings
            .get(request_id)?
            .answers
            .get(action)
            .copied()
    }

    pub fn snapshot(&self, after: Option<u64>) -> Option<Snapshot> {
        let mut store = self.0.store.lock().unwrap_or_else(|p| p.into_inner());
        let mut state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
        if after.is_some_and(|generation| generation >= state.generation) && !store.dirty {
            return None;
        }
        if let Err(error) = store.publish_files(&mut state) {
            state.error = Some(format!("Cannot read reported edits: {error}"));
        }
        let refresh_publication =
            store.presented_generation != Some(state.generation) || store.dirty;
        let mut fill = false;
        if store.dirty {
            match store.window_reusing(&mut state.items) {
                Ok(window) => {
                    state.items = window.items;
                    state.has_earlier = window.has_earlier;
                    state.has_later = window.has_later;
                    fill = store.wants_fill();
                    state.history = window.history;
                }
                Err(error) => {
                    state.error = Some(format!("Cannot page owned transcript cache: {error}"))
                }
            }
        }
        if refresh_publication {
            store.publish_copy_sources(&mut state);
            store.presented_generation = Some(state.generation);
            store.presented_file_changes = Some((
                state.file_changes.revision,
                state.file_changes.coverage.clone(),
            ));
            store.presentation = None;
            store.presented_children = state
                .subagents
                .iter()
                .map(|agent| (agent.id.clone(), agent.items.clone()))
                .collect();
        }
        let mut snapshot = state.clone();
        snapshot.sampled_at = observed_at();
        drop(state);
        drop(store);
        if fill && self.0.visible.load(Ordering::Acquire) {
            self.wake();
        }
        Some(snapshot)
    }
    /// The last publication is retained for other readers of the same revision.
    /// Readers that missed it receive the authoritative full snapshot instead.
    pub(crate) fn presentation(
        &self,
        chat_id: crate::model::TerminalId,
        after: Option<u64>,
    ) -> Option<crate::terminal_ipc::ServerResponse> {
        let store = self.0.store.lock().unwrap_or_else(|p| p.into_inner());
        self.presentation_locked(chat_id, after, store, |_| {})
    }

    fn presentation_locked(
        &self,
        chat_id: crate::model::TerminalId,
        after: Option<u64>,
        mut store: std::sync::MutexGuard<'_, Store>,
        sample: impl FnOnce(&Snapshot),
    ) -> Option<crate::terminal_ipc::ServerResponse> {
        let mut state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
        if after == Some(state.generation) && !store.dirty {
            sample(&state);
            return None;
        }
        let mut fill = false;
        if store.presented_generation != Some(state.generation) || store.dirty {
            if let Err(error) = store.publish_files(&mut state) {
                state.error = Some(format!("Cannot read reported edits: {error}"));
            }
            let baseline = store.presented_generation;
            let changes = if store.dirty {
                match store.window_reusing(&mut state.items) {
                    Ok(window) => {
                        state.items = window.items;
                        state.has_earlier = window.has_earlier;
                        state.has_later = window.has_later;
                        fill = store.wants_fill();
                        state.history = window.history;
                        window.changes
                    }
                    Err(error) => {
                        state.error = Some(format!("Cannot page owned transcript cache: {error}"));
                        Vec::new()
                    }
                }
            } else {
                Vec::new()
            };
            store.publish_copy_sources(&mut state);
            store.presentation = baseline
                .filter(|generation| *generation < state.generation)
                .map(|base_generation| {
                    let children = state
                        .subagents
                        .iter()
                        .map(|agent| {
                            let previous: BTreeMap<_, _> = store
                                .presented_children
                                .get(&agent.id)
                                .into_iter()
                                .flatten()
                                .map(|item| (item.id.as_str(), item))
                                .collect();
                            crate::chat::presentation::ChildUpdate {
                                id: agent.id.clone(),
                                order: agent.items.iter().map(|item| item.id.clone()).collect(),
                                changes: agent
                                    .items
                                    .iter()
                                    .filter(|item| {
                                        previous
                                            .get(item.id.as_str())
                                            .is_none_or(|old| !Arc::ptr_eq(old, item))
                                    })
                                    .map(|item| {
                                        crate::chat::presentation::ItemChange::between(
                                            previous.get(item.id.as_str()).map(|old| old.as_ref()),
                                            item,
                                        )
                                    })
                                    .collect(),
                            }
                        })
                        .collect();
                    let items = std::mem::take(&mut state.items);
                    let child_items: Vec<_> = state
                        .subagents
                        .iter_mut()
                        .map(|agent| std::mem::take(&mut agent.items))
                        .collect();
                    let file_changes_unchanged = store.presented_file_changes.as_ref().is_some_and(
                        |(revision, coverage)| {
                            *revision == state.file_changes.revision
                                && coverage == &state.file_changes.coverage
                        },
                    );
                    let retained_files = if file_changes_unchanged {
                        Some(std::mem::take(&mut state.file_changes))
                    } else {
                        None
                    };
                    let metadata = state.clone();
                    if let Some(files) = retained_files {
                        state.file_changes = files;
                    }
                    state.items = items;
                    for (agent, items) in state.subagents.iter_mut().zip(child_items) {
                        agent.items = items;
                    }
                    crate::chat::presentation::Presentation {
                        file_changes_unchanged,
                        base_generation,
                        metadata,
                        order: state.items.iter().map(|item| item.id.clone()).collect(),
                        changes,
                        children,
                    }
                });
            store.presented_generation = Some(state.generation);
            store.presented_file_changes = Some((
                state.file_changes.revision,
                state.file_changes.coverage.clone(),
            ));
            store.presented_children = state
                .subagents
                .iter()
                .map(|agent| (agent.id.clone(), agent.items.clone()))
                .collect();
        }
        sample(&state);
        let response = if let Some(presentation) = store
            .presentation
            .as_ref()
            .filter(|update| after == Some(update.base_generation))
        {
            let mut update = presentation.clone();
            update.metadata.sampled_at = observed_at();
            crate::terminal_ipc::ServerResponse::ChatUpdate { chat_id, update }
        } else {
            let mut snapshot = state.clone();
            snapshot.sampled_at = observed_at();
            crate::terminal_ipc::ServerResponse::ChatSnapshot {
                chat_id,
                snapshot: Some(snapshot),
            }
        };
        drop(state);
        drop(store);
        if fill && self.0.visible.load(Ordering::Acquire) {
            self.wake();
        }
        Some(response)
    }
    pub fn session_id(&self) -> Option<String> {
        self.0
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .session_id
            .clone()
    }
    /// Whether the provider answered its initialize handshake.
    pub(crate) fn is_ready(&self) -> bool {
        self.0.state.lock().unwrap_or_else(|p| p.into_inner()).ready
    }
    /// How long the server this conversation launched has so far waited
    /// behind another process's file lock instead of starting, such as Codex
    /// queueing app-server startups that share one `CODEX_HOME`. Callers that
    /// bound the whole startup extend their deadline by it.
    pub(crate) fn startup_lock_wait(&self) -> Duration {
        Duration::from_millis(self.0.startup_lock_wait.load(Ordering::Acquire))
    }

    /// Identity received from the provider, not the speculative launch selector.
    pub(crate) fn confirmed_session_id(&self) -> Option<String> {
        self.0
            .confirmed_session
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }
    pub(crate) fn execution_environment(&self) -> crate::terminal_ipc::ChatExecutionEnvironment {
        self.0.execution_environment.clone()
    }
    pub(crate) fn recovery_environment(&self) -> BTreeMap<String, String> {
        self.0.recovery_environment.clone()
    }
    pub fn is_completed(&self) -> bool {
        self.0.completed.load(Ordering::Acquire)
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn native_exit_pending(&self) -> bool {
        self.0.native_installed.load(Ordering::Acquire)
            && self.0.native_exit_pending.load(Ordering::Acquire)
            && !self.0.stop.load(Ordering::Acquire)
            && !self.0.preserve_native.load(Ordering::Acquire)
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn settle_lost_native_owner(&self) -> NativeExit {
        if !self.native_exit_pending() {
            return NativeExit::Unobservable;
        }
        // Keep explicit Close serialized with the retry and let the worker
        // publish its own result first. The worker's wake can reach lifecycle
        // maintenance before its thread has returned.
        let Ok(worker) = self.0.worker.try_lock() else {
            return NativeExit::Pending;
        };
        if !self.native_exit_pending() {
            return NativeExit::Unobservable;
        }
        if !worker.as_ref().is_some_and(JoinHandle::is_finished) {
            return NativeExit::Pending;
        }
        let mut retained = self
            .0
            .retained_native
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let mut detached = self
            .0
            .detached_native
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let settled = match (retained.as_mut(), detached.as_ref()) {
            (Some(holder), None) => holder.retire_after_transport_loss(),
            (None, Some(owner)) => owner.retire_after_transport_loss(),
            _ => Ok(NativeExit::Unobservable),
        };
        match settled {
            Ok(NativeExit::Exited) => {}
            Ok(NativeExit::Unobservable) => {
                self.0.native_exit_pending.store(false, Ordering::Release);
                return NativeExit::Unobservable;
            }
            Ok(exit) => return exit,
            Err(_) => return NativeExit::Pending,
        }
        retained.take();
        detached.take();
        let generation = {
            let mut state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
            state.native_continuity = super::NativeContinuity::ReconnectOnly;
            state.generation += 1;
            state.generation
        };
        // A provider that outlived its worker might have consumed its queue.
        // Do not recover the actor's last unconfirmed copy of that input.
        self.0.completed.store(true, Ordering::Release);
        self.0.native_exit_pending.store(false, Ordering::Release);
        drop(detached);
        drop(retained);
        drop(worker);
        (self.0.notify)(Update::Observed { generation });
        if self.0.visible.load(Ordering::Acquire) {
            (self.0.notify)(Update::Presentation);
        }
        NativeExit::Exited
    }

    fn exited_recovery_queue(&self) -> Option<Arc<[super::QueuedMessage]>> {
        self.0
            .exited_recovery_queue
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    fn stopped_claude_settings(&self) -> Option<super::protocol::claude::ResumeSettings> {
        self.0
            .stopped_claude_settings
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }
    /// When the latest turn and its delegated work finished, in daemon Unix
    /// milliseconds; absent while a turn runs or before the first one ends.
    /// Like [`Self::failure`], this reads no transcript.
    pub fn finished_at(&self) -> Option<u64> {
        self.0
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .finished_at
    }
    /// The recorded failure, without rebuilding the transcript window. Restore polls
    /// this; it must never pay for a multi-megabyte snapshot.
    pub fn failure(&self) -> Option<String> {
        if let Some(error) = self
            .0
            .failure
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
        {
            return Some(error);
        }
        self.0
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .error
            .clone()
    }
    pub(crate) fn history_is_covered_by(&self, reloaded: &Store) -> Result<bool, String> {
        self.0
            .store
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_covered_by(reloaded)
    }

    pub(crate) fn is_read_only_history(&self) -> bool {
        self.0.history_only
    }

    pub fn owns_work(&self) -> bool {
        !self.0.history_only
            && (!self.is_completed()
                || self
                    .0
                    .failure
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .is_some())
    }
    /// What the conversation is doing, read without loading its transcript.
    pub(crate) fn activity(&self) -> crate::agent::ActivityState {
        self.0
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .activity()
    }

    /// Whether the conversation's own turn is under way or awaiting the user,
    /// apart from its background children: the states in which it takes no
    /// prompt.
    pub(crate) fn turn_accepted(&self) -> bool {
        self.0
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .turn_accepted()
    }

    /// Update preflights need activity without loading the transcript window.
    pub(crate) fn update_activity(&self) -> (bool, bool) {
        let state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
        (state.holds_work(), state.ready)
    }
    /// How many turns the conversation has started.
    pub(crate) fn turn_generation(&self) -> u64 {
        self.0
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .turn_generation
    }

    /// Whether the conversation would take a prompt now without interrupting
    /// a turn or passing over a question it put to the user.
    pub(crate) fn is_idle(&self) -> bool {
        let state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
        accepts_prompt(&state) && self.can_admit_work()
    }

    fn can_admit_work(&self) -> bool {
        !self.is_completed()
            && !self.0.draining.load(Ordering::Acquire)
            && !self.0.compaction_pending.load(Ordering::Acquire)
    }
    /// [`Self::is_idle`], and the provider holds nothing the person queued:
    /// whether the courier may start a turn now.
    pub(crate) fn takes_courier(&self) -> bool {
        let state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
        accepts_courier(&state) && self.can_admit_work()
    }
    /// See [`Handle::courier_entry`](handle::Handle::courier_entry).
    pub(crate) fn courier_entry(&self) -> Option<CourierEntry> {
        let state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
        if !self.can_admit_work() {
            None
        } else if accepts_courier(&state) {
            Some(CourierEntry::Prompt)
        } else {
            self.courier_steerable().then_some(CourierEntry::Steer)
        }
    }

    /// Whether the actor last published that the courier may steer.
    pub(crate) fn courier_steerable(&self) -> bool {
        self.0.courier_steerable.load(Ordering::Acquire)
    }
    /// Pending questions and approvals, read without loading the transcript.
    pub(crate) fn requests(&self) -> Vec<super::Request> {
        self.0
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .requests
            .clone()
    }
    pub(crate) fn work_hold(&self) -> super::WorkHold {
        self.0
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .work_hold()
    }
    /// Provider-confirmed model status without hydrating the transcript.
    pub(crate) fn active_model(&self) -> (u64, Option<super::ActiveModel>) {
        let state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
        (state.active_model_revision, state.active_model.clone())
    }
    /// What the runtime observed of the conversation's prompt cache.
    pub(crate) fn prompt_cache(&self) -> crate::chat::prompt_cache::Activity {
        self.0.prompt_cache.activity()
    }
    /// The conversation's context as of its latest usage reading.
    pub(crate) fn context_tokens(&self) -> u64 {
        self.0
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .usage
            .context_tokens
    }
    /// How the provider addresses this conversation's subagents, where that
    /// is not by the IDs its snapshot lists them under.
    pub(crate) fn agent_addresses(&self) -> Vec<AgentAddress> {
        self.0.agent_addresses.list()
    }
    pub(crate) fn background_subagents(&self) -> Vec<String> {
        let state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
        state
            .subagents
            .iter()
            .filter(|agent| agent.background && agent.is_live())
            .map(|agent| agent.id.clone())
            .collect()
    }

    /// See [`Handle::stops_schedule`].
    pub(crate) fn stops_schedule(&self) -> bool {
        self.0
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .capabilities
            .stops_schedule
    }

    /// See [`Handle::show_settled_schedule`].
    pub(crate) fn show_settled_schedule(&self, schedule: super::Schedule) -> bool {
        if !self.is_completed() {
            return false;
        }
        let (generation, outline) = {
            let mut state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
            if !state.capabilities.stops_schedule {
                return false;
            }
            if state.schedule == schedule {
                return true;
            }
            state.schedule = schedule;
            state.generation += 1;
            (state.generation, state.schedule.outline())
        };
        (self.0.notify)(Update::Observed { generation });
        // A window learns of it for every chat it holds, as it does of a
        // running conversation's.
        (self.0.notify)(Update::Schedule {
            generation,
            schedule: outline,
        });
        true
    }

    /// See [`Handle::schedule_outline`].
    pub(crate) fn schedule_outline(&self) -> super::Schedule {
        self.0
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .schedule
            .outline()
    }

    /// Until when what the provider scheduled may still start a turn; see
    /// [`super::Schedule::pending_until`].
    pub(crate) fn schedule_pending_until(&self) -> Option<u64> {
        self.0
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .schedule
            .pending_until()
    }

    /// See [`super::Snapshot::background_tasks`].
    pub(crate) fn background_tasks(&self) -> usize {
        self.0
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .background_tasks
    }

    pub(crate) fn background_stops(&self) -> super::BackgroundStops {
        let state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
        super::BackgroundStops::of(&state)
    }

    pub(crate) fn interrupt_subagents(&self) -> Vec<String> {
        let state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
        state
            .subagents
            .iter()
            .filter(|agent| agent.stopped_by_interrupt(&state.capabilities))
            .map(|agent| agent.id.clone())
            .collect()
    }
    /// A coherent resident naming projection. Never opens the transcript Store,
    /// pages history or touches the filesystem; safe at host admission points.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn conversation_title(
        &self,
    ) -> Result<(Option<String>, Option<String>), TitleUnavailable> {
        self.conversation_naming()
            .map(|naming| (naming.session, naming.provider))
    }

    pub(crate) fn conversation_naming(&self) -> Result<ConversationNaming, TitleUnavailable> {
        let state = self.0.state.try_lock().map_err(|error| match error {
            std::sync::TryLockError::WouldBlock => TitleUnavailable::Busy,
            std::sync::TryLockError::Poisoned(_) => TitleUnavailable::Poisoned,
        })?;
        Ok(ConversationNaming {
            session: state.session_id.clone(),
            provider: state.title.clone(),
            provider_cleared: state.provider_title_cleared,
            opening: state.opening_title.clone(),
        })
    }

    /// The provider-reported title, read without loading the transcript.
    pub(crate) fn title(&self) -> Option<String> {
        self.0
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .title
            .clone()
    }
    #[cfg(any(test, feature = "test-support"))]
    pub fn resource_lifetime(&self) -> impl Fn() -> bool + use<> {
        let inner = Arc::downgrade(&self.0);
        move || inner.upgrade().is_some()
    }
    pub(crate) fn commit_native_installation(&self) {
        self.0.native_installed.store(true, Ordering::Release);
        #[cfg(target_os = "linux")]
        if self.native_exit_pending() {
            crate::daemon::wake();
        }
    }

    pub(crate) fn native_continuity(&self) -> super::NativeContinuity {
        self.0
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .native_continuity
            .clone()
    }

    pub(crate) fn preserve_for_restart(&self) -> Result<(), String> {
        if !matches!(
            self.native_continuity(),
            super::NativeContinuity::Durable { .. }
        ) {
            return Err("This native provider has no verified durable owner".into());
        }
        if self.0.completed.load(Ordering::Acquire)
            && self
                .0
                .state
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .provider_parked
        {
            // A timed park has already settled the provider for shutdown.
            return Ok(());
        }
        if self.0.release_native.load(Ordering::Acquire) {
            return Err("Native provider has already been explicitly closed".into());
        }
        self.0.preserve_native.store(true, Ordering::Release);
        self.close_inner(true)
    }

    pub(crate) fn close_for_resume(&self) -> Result<(), String> {
        if matches!(
            self.native_continuity(),
            super::NativeContinuity::Durable { .. }
        ) {
            self.0.retain_cleanup_receipt.store(true, Ordering::Release);
        }
        self.close()
    }

    /// Decides, before the close, whether it leaves running the work the
    /// provider had already detached from itself. See [`DetachedWork`].
    pub(crate) fn decide_detached_work(&self, detached: DetachedWork) {
        self.0.detached_work.decide(detached);
    }

    /// Whether teardown found the provider killed by something outside
    /// cagents. Known once the provider's teardown has run.
    pub(crate) fn provider_was_force_stopped(&self) -> bool {
        self.0.detached_work.was_force_stopped()
    }

    fn detached_cleanup_proved(&self) -> bool {
        #[cfg(target_os = "linux")]
        return true;
        #[cfg(target_os = "macos")]
        return self
            .0
            .completed_descendants
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_mut()
            .is_some_and(|tracker| tracker.prove_empty());
    }

    #[cfg(target_os = "macos")]
    fn stop_observed_detached(&self) -> Result<(), String> {
        let mut completed = self
            .0
            .completed_descendants
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        match &mut *completed {
            Some(tracker) => tracker
                .stop_known(Duration::from_secs(2))
                .map_err(|error| error.to_string()),
            None => Ok(()),
        }
    }

    pub fn close(&self) -> Result<(), String> {
        if self.0.native_installed.load(Ordering::Acquire) {
            self.0.release_native.store(true, Ordering::Release);
        }
        self.close_inner(false)
    }

    fn request_stop(&self) {
        self.0.stop.store(true, Ordering::Release);
        self.wake();
    }

    fn close_inner(&self, preserving: bool) -> Result<(), String> {
        self.request_stop();
        // Serialize explicit closes through the join. A protocol failure is
        // still useful diagnostic history, but it must not prevent retiring an
        // actor whose process teardown has subsequently completed.
        let mut worker = self.0.worker.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(worker) = worker.take()
            && worker.join().is_err()
        {
            let error =
                "Native chat worker did not shut down cleanly; provider state is unconfirmed"
                    .to_owned();
            // Even if the panic happened after the completion publication,
            // repeated closes must preserve the uncertain teardown outcome.
            self.0.completed.store(false, Ordering::Release);
            *self.0.failure.lock().unwrap_or_else(|p| p.into_inner()) = Some(error.clone());
            return Err(error);
        }
        let parked_generation = {
            let mut retained = self
                .0
                .retained_native
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if let Some(holder) = retained.as_mut() {
                let parked = holder.codex_park_pending()
                    && self.0.detached_work.holder() == DetachedWork::Spare;
                self.0.detached_work.close_holder(
                    holder,
                    self.0.retain_cleanup_receipt.load(Ordering::Acquire),
                    None,
                )?;
                retained.take();
                let generation = parked.then(|| {
                    // The actor has already exited. Publish its parked
                    // presentation once the retained receipt proves teardown.
                    self.0
                        .failure
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .take();
                    let mut state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
                    state.provider_parked = true;
                    state.generation += 1;
                    state.generation
                });
                self.0.completed.store(true, Ordering::Release);
                generation
            } else {
                None
            }
        };
        if !preserving && self.0.native_installed.load(Ordering::Acquire) {
            let mut detached = self
                .0
                .detached_native
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if let Some(owner) = detached.as_ref() {
                owner.close_with(
                    self.0.retain_cleanup_receipt.load(Ordering::Acquire),
                    self.0.detached_work.holder(),
                )?;
                detached.take();
            }
        }
        if let Some(generation) = parked_generation {
            drop(worker);
            (self.0.notify)(Update::Observed { generation });
            if self.0.visible.load(Ordering::Acquire) {
                (self.0.notify)(Update::Presentation);
            }
        }
        if self.is_completed() {
            return Ok(());
        }
        match self
            .0
            .failure
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
        {
            Some(error) => Err(error),
            None => {
                Err("Native chat teardown did not complete; provider state is unconfirmed".into())
            }
        }
    }
}

/// Validate local launch and adapter initialization before stopping an existing CLI.
pub fn preflight(spec: &ProcessSpec, initial: &mut Step) -> Result<Store, String> {
    preflight_for_start(spec, initial).map_err(|error| error.to_string())
}

pub fn preflight_for_start(spec: &ProcessSpec, initial: &mut Step) -> Result<Store, SetupError> {
    preflight_inner(spec, initial, false)
}

/// Only an authenticated retained server can restore its read-only connection
/// after the original directory was removed. Authorizing commands still check
/// the retained execution policy in the actor before any provider write.
pub fn preflight_retained_for_start(
    spec: &ProcessSpec,
    initial: &mut Step,
) -> Result<Store, SetupError> {
    if !matches!(spec.transport, TransportSpec::UnixWebSocket { .. }) {
        return Err("Retained preflight cannot launch a provider".into());
    }
    preflight_inner(spec, initial, true)
}

fn preflight_inner(
    spec: &ProcessSpec,
    initial: &mut Step,
    retained: bool,
) -> Result<Store, SetupError> {
    use std::os::unix::ffi::OsStrExt;
    if !retained
        && !matches!(spec.transport, TransportSpec::History)
        && !spec.working_directory.is_dir()
    {
        return Err(SetupError::Unavailable(
            "Provider working directory does not exist".into(),
        ));
    }
    if spec.program.is_empty()
        || spec.program.contains('\0')
        || spec.arguments.iter().any(|arg| arg.contains('\0'))
        || spec
            .environment
            .iter()
            .any(|(key, value)| key.is_empty() || key.contains(['\0', '=']) || value.contains('\0'))
    {
        return Err(
            "Provider launch contains invalid executable, argument, or environment data".into(),
        );
    }
    if matches!(
        spec.transport,
        TransportSpec::JsonLines | TransportSpec::OwnedUnixWebSocket { .. }
    ) {
        let paths = if spec.program.contains('/') {
            vec![spec.working_directory.join(&spec.program)]
        } else {
            let path = spec
                .environment
                .get("PATH")
                .cloned()
                .unwrap_or_else(|| "/usr/bin:/bin".into());
            std::env::split_paths(&path)
                .map(|directory| spec.working_directory.join(directory).join(&spec.program))
                .collect()
        };
        if !paths.iter().any(|path| {
            path.is_file()
                && std::ffi::CString::new(path.as_os_str().as_bytes())
                    .is_ok_and(|path| unsafe { libc::access(path.as_ptr(), libc::X_OK) } == 0)
        }) {
            return Err(SetupError::Unavailable(
                crate::chat::failure::provider_not_installed(&spec.program),
            ));
        }
    }
    let mut queued = 0usize;
    for frame in &initial.writes {
        let mut count = ByteCounter(0);
        serde_json::to_writer(&mut count, frame)
            .map_err(|error| SetupError::Invalid(error.to_string()))?;
        if count.0 > FRAME_LIMIT {
            return Err("Provider initialization frame exceeds 32 MiB".into());
        }
        queued = queued.saturating_add(count.0 + 1);
    }
    if queued > QUEUE_LIMIT {
        return Err("Provider initialization exceeds stdin queue capacity".into());
    }
    let mut store = Store::new().map_err(SetupError::Unavailable)?;
    if spec.followed {
        store.follow();
    }
    store.file_cwd = Some(spec.working_directory.clone());
    let mut metadata = Vec::new();
    for mut event in initial.events.drain(..) {
        if let Event::Error {
            message,
            fatal: true,
        } = &event
        {
            return Err(SetupError::Invalid(message.clone()));
        }
        let lookup = recognize_event(spec.messages.as_deref(), &mut event);
        store.startup_receipt_retries.extend(lookup.pending);
        metadata.extend(store.apply_for_start(event)?);
    }
    let mut count = ByteCounter(0);
    // Addresses are delivered independently of the presentation and cover
    // the entire history, including pages the reader has not loaded yet.
    serde::Serializer::collect_seq(
        &mut serde_json::Serializer::new(&mut count),
        metadata
            .iter()
            .filter(|event| !matches!(event, Event::AgentAddress(_))),
    )
    .map_err(|error| SetupError::Invalid(error.to_string()))?;
    // Child transcripts are bounded presentation items, not long-lived
    // request/model metadata. The actor checks that metadata alone stays
    // under STATE_LIMIT after applying this initial batch.
    if count.0 > 4 * STATE_LIMIT {
        return Err("Provider initial presentation exceeds IPC capacity".into());
    }
    initial.events = metadata;
    Ok(store)
}
impl Drop for Inner {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = self
            .wake
            .get_mut()
            .unwrap_or_else(|p| p.into_inner())
            .write(&[1]);
        if let Some(worker) = self
            .worker
            .get_mut()
            .unwrap_or_else(|p| p.into_inner())
            .take()
            // The worker's own final notification can release the last
            // handle, for example when the host retires its record. That
            // thread is already finishing, and joining itself panics.
            && worker.thread().id() != thread::current().id()
        {
            let _ = worker.join();
        }
    }
}
impl super::protocol::LaunchCleanup for LocalHandle {
    fn cleanup(&self) -> Result<super::protocol::LaunchOutcome, String> {
        #[cfg(target_os = "macos")]
        if self.0.detached_work.get() == Some(DetachedWork::Spare) {
            return Err("Launch cleanup requires an exact detached-work stop".into());
        }
        self.request_stop();
        let deadline = Instant::now() + IO_TIMEOUT + super::TERMINATE_GRACE;
        while !self.is_completed()
            && !self.0.worker.try_lock().is_ok_and(|worker| {
                worker
                    .as_ref()
                    .is_none_or(std::thread::JoinHandle::is_finished)
            })
        {
            if Instant::now() >= deadline {
                return Err(
                    "Provider startup has not become quiescent; its cleanup owner is retained"
                        .into(),
                );
            }
            thread::sleep(Duration::from_millis(10));
        }
        self.close()?;
        #[cfg(target_os = "macos")]
        if crate::daemon::adopted_orphans::sweeping() && !self.detached_cleanup_proved() {
            return Err("Retained launch did not prove detached provider cleanup".into());
        }
        Ok(super::protocol::LaunchOutcome::TeardownProved)
    }
}

/// `wake` is written when the provider's scope reports a command stopped for
/// memory, so the actor can say so.
fn spawn_provider(
    spec: &ProcessSpec,
    stop: &AtomicBool,
    wake: Option<UnixStream>,
    private_temp: bool,
) -> Result<Option<ChildGuard>, String> {
    if matches!(
        spec.transport,
        TransportSpec::History | TransportSpec::UnixWebSocket { .. }
    ) {
        return Ok(None);
    }
    if let Some(context) = &spec.execution {
        context.verify_directory(&spec.working_directory)?;
    }
    let pipes = matches!(spec.transport, TransportSpec::JsonLines);
    let mut process = Process::new(&spec.program);
    process
        .args(&spec.arguments)
        .env_clear()
        // Callers withhold these already; no path may hand a provider the
        // session its daemon or a saved recipe came from.
        .envs(
            spec.environment
                .iter()
                .filter(|(name, _)| !crate::agent::is_session_variable(name)),
        );
    let original = spec
        .execution
        .as_ref()
        .map(|context| {
            let descriptor = context.directory_descriptor();
            if descriptor.is_none() && context.directory_identity()?.is_some() {
                return Err(
                    "Admitted provider context has no original directory descriptor".to_owned(),
                );
            }
            Ok(descriptor)
        })
        .transpose()?
        .flatten();
    let directory = match original {
        Some(directory) => directory,
        None => {
            use std::os::unix::fs::OpenOptionsExt;
            Arc::new(
                std::fs::OpenOptions::new()
                    .read(true)
                    .custom_flags(crate::fs_safety::DIRECTORY_HANDLE | libc::O_CLOEXEC)
                    .open(&spec.working_directory)
                    .map_err(|error| error.to_string())?,
            )
        }
    };
    let configure = |command: &mut Process| {
        command
            .stdin(if pipes { Stdio::piped() } else { Stdio::null() })
            .stdout(if pipes { Stdio::piped() } else { Stdio::null() })
            .stderr(if pipes { Stdio::piped() } else { Stdio::null() })
            .process_group(0);
        crate::descriptor_limit::inherit(command);
        let directory = directory.clone();
        // SAFETY: fchdir is async-signal-safe; the captured File remains open
        // across fork until the provider execs.
        unsafe {
            command.pre_exec(move || {
                if libc::fchdir(directory.as_raw_fd()) == 0 {
                    Ok(())
                } else {
                    Err(std::io::Error::last_os_error())
                }
            });
        }
    };
    let account_lease =
        crate::account::registry::authorize_command(&process).map_err(|e| e.to_string())?;
    if stop.load(Ordering::Acquire) {
        return Err("Provider startup was cancelled before process creation".into());
    }
    let mut temp = if private_temp {
        use crate::daemon::codex_temp::{PrivateDir, TEMP_ENV_KEYS};

        let inherited = spec.environment.get("TMPDIR").map(std::ffi::OsStr::new);
        let temporary =
            PrivateDir::create_for_launch(inherited, Some(&directory), &spec.working_directory)
                .map_err(|error| {
                    format!("Cannot create private Codex temporary directory: {error}")
                })?;
        process.envs(TEMP_ENV_KEYS.map(|key| (key, temporary.path())));
        Some(temporary)
    } else {
        None
    };
    // A retained actor sweeps its unregistered exited children; this
    // registration keeps the provider's status for its ChildGuard.
    let activity = crate::account::login_activity::Launch::for_program(
        std::ffi::OsStr::new(&spec.program),
        spec.arguments.first().map(std::ffi::OsStr::new),
        Some(&spec.working_directory),
        |key| spec.environment.get(key).map(std::ffi::OsString::from),
        crate::account::login_activity::ProcessKind::Chat,
    );
    let failure = |e| format!("Cannot start {}: {e}", spec.program);
    #[cfg(target_os = "linux")]
    let isolate = |error| format!("Cannot isolate hosted provider {}: {error}", spec.program);
    #[cfg(target_os = "linux")]
    let (child, registration, gate) =
        match crate::daemon::process_scope::HostedScope::for_launch().map_err(isolate)? {
            Some(scope) => {
                let (child, registration, gate) =
                    provider_exec::ExecGate::spawn(configure).map_err(failure)?;
                (child, registration, Some((scope, gate)))
            }
            None => {
                configure(&mut process);
                let (child, registration) =
                    crate::daemon::adopted_orphans::spawn_owned(&mut process).map_err(failure)?;
                (child, registration, None)
            }
        };
    #[cfg(target_os = "macos")]
    let (child, registration, descendants) = {
        drop(wake);
        configure(&mut process);
        if crate::daemon::adopted_orphans::sweeping() {
            let (child, registration, tracker) =
                crate::daemon::adopted_orphans::spawn_tracked(process).map_err(failure)?;
            (child, registration, Some(tracker))
        } else {
            let (child, registration) =
                crate::daemon::adopted_orphans::spawn_owned(&mut process).map_err(failure)?;
            (child, registration, None)
        }
    };
    #[cfg(target_os = "linux")]
    let execed = gate.is_none();
    #[cfg(target_os = "macos")]
    let execed = true;
    if execed && let Some(temporary) = &mut temp {
        temporary.launched();
    }
    let mut child = ChildGuard::new(child, registration)
        .map_err(|e| format!("Cannot retain {} process identity: {e}", spec.program))?;
    #[cfg(target_os = "macos")]
    {
        child.stop_detached = descendants.is_some();
        child.descendants = descendants;
    }
    child.directory = Some(directory);
    child._temp = temp;
    #[cfg(target_os = "linux")]
    if let Some((scope, gate)) = gate {
        let pid = child.child.id();
        let (membership, scope) = scope.enroll_divided(pid).map_err(isolate)?;
        child.scope = scope;
        if stop.load(Ordering::Acquire) {
            return Err("Provider startup was cancelled before exec".into());
        }
        if let Some(temporary) = &mut child._temp {
            temporary.launched();
        }
        child.stop_detached = true;
        gate.release(&process, membership)
            .map_err(|error| format!("Cannot start {}: {error}", spec.program))?;
        child.stop_detached = false;
        if let Some(scope) = &mut child.scope
            && let Err(error) = scope.keep_commands_apart(
                child.identity.process(),
                &[],
                crate::daemon::process_scope::CommandStopReporter::Local(wake),
            )
        {
            tracing::warn!(%error, pid, "cannot monitor provider command cgroups");
        }
    }
    drop(account_lease);
    child.activity = activity.and_then(|activity| activity.started(child.child.id()));
    Ok(Some(child))
}

/// Sole reaper of the provider leader. Observations retain its zombie until
/// every group signal is finished, so its numeric PID/PGID cannot be recycled.
/// An owner's decision about the work its provider detached. Until it
/// decides, each teardown keeps what it did before decisions existed: a
/// direct provider's leaves that work running unless the provider was
/// force-stopped, and a native holder stops it with the provider.
#[derive(Default)]
struct DetachedDecision(std::sync::atomic::AtomicU8, AtomicBool);
impl DetachedDecision {
    /// Something outside cagents killed the provider, such as the system
    /// for memory: what it left would hold that memory, so nothing is spared.
    fn force_stopped(&self) {
        self.1.store(true, Ordering::Release);
    }
    fn was_force_stopped(&self) -> bool {
        self.1.load(Ordering::Acquire)
    }
    const STOP: u8 = 1;
    const SPARE: u8 = 2;
    #[cfg(target_os = "macos")]
    const UPDATE: u8 = 3;

    #[cfg(target_os = "macos")]
    fn commit_update_release(&self) {
        self.0.store(Self::UPDATE, Ordering::Release);
    }

    fn decide(&self, detached: DetachedWork) {
        let value = match detached {
            DetachedWork::Stop => Self::STOP,
            DetachedWork::Spare => Self::SPARE,
        };
        #[cfg(target_os = "linux")]
        self.0.store(value, Ordering::Release);
        #[cfg(target_os = "macos")]
        let _ = self
            .0
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |current| {
                (current != Self::UPDATE).then_some(value)
            });
    }

    fn close_holder(
        &self,
        holder: &mut super::native_holder::Holder,
        retain: bool,
        parked: Option<&super::native_holder::CodexParkedProof>,
    ) -> Result<(), String> {
        #[cfg(target_os = "macos")]
        if self.0.load(Ordering::Acquire) == Self::UPDATE {
            return holder.close_for_update();
        }
        let detached = self.holder();
        holder.close_with_parked_proof(
            retain,
            detached,
            parked.filter(|_| detached == DetachedWork::Spare),
        )
    }

    fn get(&self) -> Option<DetachedWork> {
        match self.0.load(Ordering::Acquire) {
            Self::STOP => Some(DetachedWork::Stop),
            Self::SPARE => Some(DetachedWork::Spare),
            _ => None,
        }
    }
    fn holder(&self) -> DetachedWork {
        self.get().unwrap_or(DetachedWork::Stop)
    }
}
struct ChildGuard {
    child: Child,
    identity: crate::pinned_process::PinnedChild,
    terminated: bool,
    directory: Option<Arc<std::fs::File>>,
    /// The provider's cgroup scope, when the OS user manager provided one.
    scope: Option<crate::daemon::process_scope::ProviderScope>,
    /// Whether the provider had been force-stopped, settled by the first
    /// teardown: a retry must not take cagents' own `SIGKILL` for one.
    force_stopped: Option<bool>,
    /// Whether teardown also ends the commands the provider detached, as
    /// when its owner decided to stop them.
    stop_detached: bool,
    #[cfg(target_os = "macos")]
    descendants: Option<crate::daemon::descendants::Tracker>,
    // Dropped after `Drop::drop` has run the final reap in `terminate`.
    _registration: crate::daemon::adopted_orphans::Registration,
    _temp: Option<crate::daemon::codex_temp::PrivateDir>,
    activity: Option<crate::account::login_activity::Activity>,
}
impl ChildGuard {
    /// Wait on the original child capability without reaping it or releasing
    /// the process-group identity needed by teardown.
    fn observe_exit_within(
        &self,
        grace: Duration,
    ) -> std::io::Result<Option<std::process::ExitStatus>> {
        let deadline = Instant::now() + grace;
        let mut announced = false;
        loop {
            if let Some(status) = self.observed_exit_status()? {
                return Ok(Some(status));
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(None);
            }
            if announced {
                // Darwin announces an exit a moment before the child can be
                // waited for, and the pin stays ready, so pause, not spin.
                std::thread::sleep(remaining.min(Duration::from_millis(1)));
                continue;
            }
            // The pin stays open throughout this non-reaping observation.
            announced = self
                .identity
                .process()
                .wait_for_exit(remaining)
                .map_err(|error| {
                    std::io::Error::other(format!(
                        "Provider exit capability became unavailable: {error}"
                    ))
                })?;
        }
    }

    /// Capture immediately after spawn, before any code can reap this child.
    fn new(
        mut child: Child,
        registration: crate::daemon::adopted_orphans::Registration,
    ) -> std::io::Result<Self> {
        // Our freshly spawned, unreaped child: its PID remains reserved even
        // if it has exited.
        let identity = match crate::pinned_process::PinnedChild::of(&child) {
            Ok(identity) => identity,
            Err(error) => {
                // Startup has not handed the child to another owner. Keep the
                // leader unreaped while cleaning its original process group.
                // SAFETY: kill takes scalar arguments. The unreaped leader
                // keeps its pid, and so its group's, from being reused.
                let group_cleanup =
                    if unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) } == 0 {
                        Ok(())
                    } else {
                        let error = std::io::Error::last_os_error();
                        if error.raw_os_error() == Some(libc::ESRCH) {
                            Ok(())
                        } else {
                            Err(std::io::Error::new(
                                error.kind(),
                                format!("process group: {error}"),
                            ))
                        }
                    };
                let cleanup = child
                    .kill()
                    .and_then(|()| child.wait().map(|_| ()))
                    .and(group_cleanup);
                return Err(match cleanup {
                    Ok(()) => error,
                    Err(cleanup) => std::io::Error::new(
                        error.kind(),
                        format!("{error}; provider startup cleanup is unconfirmed: {cleanup}"),
                    ),
                });
            }
        };
        Ok(Self {
            child,
            identity,
            terminated: false,
            force_stopped: None,
            stop_detached: false,
            #[cfg(target_os = "macos")]
            descendants: None,
            directory: None,
            scope: None,
            _registration: registration,
            _temp: None,
            activity: None,
        })
    }

    /// Test fixtures spawn through the same ownership registration.
    #[cfg(test)]
    fn spawn(command: &mut Process) -> Self {
        let (child, registration) = crate::daemon::adopted_orphans::spawn_owned(command).unwrap();
        Self::new(child, registration).unwrap()
    }

    fn observed_exit_status(&self) -> std::io::Result<Option<std::process::ExitStatus>> {
        // The pin identifies the original child despite numeric PID reuse.
        // WNOWAIT leaves all reaping to terminate below.
        self.identity
            .exit_status(libc::WEXITED | libc::WNOHANG | libc::WNOWAIT)
    }

    fn terminate(&mut self) -> std::io::Result<()> {
        if self.terminated {
            return Ok(());
        }
        // ECHILD or another observation failure does not establish authority
        // over the old numeric group. Refuse before any signal in that case.
        let ended = self.observed_exit_status()?;
        // Something outside cagents force-stopped the provider, such as the
        // system for memory: a closed or finished chat is not, whether or
        // not it ignores the signals below.
        let force_stopped = *self.force_stopped.get_or_insert_with(|| {
            ended.is_some_and(|status| {
                std::os::unix::process::ExitStatusExt::signal(&status) == Some(libc::SIGKILL)
            })
        });
        let pid = self.child.id() as i32;
        #[cfg(target_os = "macos")]
        let signal_group = |signal| crate::process::identity::signal_unreaped_group(pid, signal);
        #[cfg(target_os = "linux")]
        let signal_group = |signal| {
            // SAFETY: the sole-reaper guard keeps our leader unreaped until
            // after both signals, reserving its numeric group identity.
            if unsafe { libc::kill(-pid, signal) } == 0 {
                return Ok(());
            }
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::ESRCH) {
                Ok(())
            } else {
                Err(error)
            }
        };
        signal_group(libc::SIGTERM)?;
        let deadline = Instant::now() + super::TERMINATE_GRACE;
        while Instant::now() < deadline {
            if self.observed_exit_status()?.is_some() {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        // Signal any remaining original group members while the exited
        // leader still pins the ID, then perform the sole final reap.
        signal_group(libc::SIGKILL)?;
        #[cfg(target_os = "macos")]
        let descendants = {
            let timeout = Duration::from_secs(2);
            // While the leader still reserves its ID, attempt cleanup of
            // both the original group and exact known descendants. Failure in
            // either path must not stop the other from ending known work.
            self.identity.signal(libc::SIGKILL)?;
            let group = crate::process::identity::finish_unreaped_group(pid, timeout);
            let detached = if let Some(tracker) = &mut self.descendants
                && (force_stopped || self.stop_detached)
            {
                tracker.stop_known(timeout)
            } else {
                Ok(())
            };
            group.and(detached)
        };
        // Commands in process groups of their own outlive that signal. A
        // force-stopped provider's would hold memory the system needed, with
        // no agent left to use them, so they end with it, as do those of an
        // owner that decided to stop them. Otherwise they outlive the chat,
        // as a process the agent detached asked to.
        if (force_stopped || self.stop_detached)
            && let Some(scope) = self.scope.as_mut()
            && let Err(error) = scope.end()
        {
            tracing::warn!(%error, "commands the provider left could not be ended");
        }
        self.child.wait()?;
        self.terminated = true;
        if let Some(activity) = self.activity.take() {
            activity.reaped();
        }
        #[cfg(target_os = "macos")]
        descendants?;
        Ok(())
    }
}
impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.terminate();
    }
}
fn next_newline(bytes: &[u8], scanned: &mut usize) -> Option<usize> {
    let start = *scanned;
    match bytes[start..].iter().position(|byte| *byte == b'\n') {
        Some(offset) => Some(start + offset),
        None => {
            *scanned = bytes.len();
            None
        }
    }
}

/// One serialized frame waiting for the provider's stdin.
struct QueuedWrite {
    bytes: Vec<u8>,
    /// See [`Adapter::expendable_write`].
    expendable: bool,
    queued_turn: Option<QueuedPromptWrite>,
}

struct QueuedPromptWrite {
    request: u64,
    item_ids: Vec<String>,
}

/// How long a closed provider's output is read for after it exits, for
/// whatever it wrote last.
const REMAINING_OUTPUT_WAIT: Duration = Duration::from_secs(1);

fn nonblocking(fd: &impl AsRawFd) -> Result<(), String> {
    let raw = fd.as_raw_fd();
    let flags = unsafe { libc::fcntl(raw, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(raw, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(std::io::Error::last_os_error().to_string());
    }
    Ok(())
}

/// Once the provider exits, drain only what is already buffered. A descendant
/// can keep the pipe open or continue writing after the provider is gone.
fn limit_to_buffered_pipe_bytes(
    pipe: &mut std::io::Take<impl Read + AsRawFd>,
) -> std::io::Result<()> {
    if pipe.limit() != 0 {
        let mut bytes: libc::c_int = 0;
        // SAFETY: FIONREAD writes the readable byte count into this int.
        if unsafe { libc::ioctl(pipe.get_ref().as_raw_fd(), libc::FIONREAD, &raw mut bytes) } < 0 {
            return Err(std::io::Error::last_os_error());
        }
        pipe.set_limit(bytes as u64);
    }
    Ok(())
}

struct Actor {
    /// A restart the adapter asked for, which ends [`Actor::run`] for the
    /// worker to carry out; see [`Adapter::take_restart`].
    restart: Option<super::protocol::ProviderRestart>,
    launch_account_scope: Option<crate::account::scope::LaunchAccountScope>,
    launch_context: Option<Arc<super::protocol::ExecutionContext>>,
    codex_parked_launch: Option<super::native_holder::CodexParkedLaunch>,
    codex_parked_proof: Option<super::native_holder::CodexParkedProof>,
    working_directory: std::path::PathBuf,
    child: Option<ChildGuard>,
    native_holder: Option<super::native_holder::Holder>,
    startup_lock_wait: Arc<AtomicU64>,
    upgrade_queue_budget: Option<UpgradeRestoreQueueBudget>,
    /// Whether this conversation's lack of durable continuity was logged.
    reconnect_only_reported: bool,
    /// Commands memory exhaustion stopped while this actor ran.
    command_stops: usize,
    expected_native_peer: Option<crate::daemon::holder_registry::Process>,
    native_peer: Option<crate::daemon::holder_registry::Process>,
    preserve_native: Arc<AtomicBool>,
    native_installed: Arc<AtomicBool>,
    adapter: Box<dyn Adapter>,
    provider_policy: Arc<Mutex<ProviderPolicy>>,
    state: Arc<Mutex<Snapshot>>,
    confirmed_session: Arc<Mutex<Option<String>>>,
    agent_addresses: AgentAddresses,
    prompt_cache: PromptCache,
    compaction_pending: Arc<AtomicBool>,
    courier_steerable: Arc<AtomicBool>,
    compaction_receipts: Arc<Mutex<CompactionReceipts>>,
    tracked_compaction: Option<uuid::Uuid>,
    messages: Option<Arc<MailboxRecognizer>>,
    receipt_retries: ReceiptRetries,
    store: Arc<Mutex<Store>>,
    visible: Arc<AtomicBool>,
    observe_next: Arc<AtomicBool>,
    record_observer: Option<Arc<AtomicBool>>,
    stop: Arc<AtomicBool>,
    release_native: Arc<AtomicBool>,
    /// What teardown leaves running; see [`CommandRequest::CloseIfIdle`].
    detached_work: Arc<DetachedDecision>,
    retain_cleanup_receipt: Arc<AtomicBool>,
    provider_parked: Arc<AtomicBool>,
    incoming: crossbeam_channel::Receiver<CommandRequest>,
    wake: UnixStream,
    notify: Arc<dyn Fn(Update) + Send + Sync>,
    retained_observer: Option<RetainedObserver>,
    resident_dirty: bool,
    followed_generation: Option<u64>,
    output: Vec<u8>,
    /// Prefix already checked for a delimiter in the incomplete stdio frame.
    scanned: usize,
    pending: VecDeque<QueuedWrite>,
    /// The provider's first model and effort replies may arrive separately.
    first_model_reply: Option<CommandReply>,
    /// The interactive caller waiting for the provider's exact prompt reply.
    prompt_reply: Option<(String, CommandReply)>,
    /// The courier waiting to hear whether the provider took its steer.
    courier_reply: Option<CommandReply>,
    /// The provider's output ended and every frame of it was read, so it
    /// said all it will.
    output_read: bool,
    /// The provider's stdout, kept past the read loop so that what a
    /// provider cagents closes wrote last can still be read.
    stdout_reserve: Option<std::fs::File>,
    offset: usize,
    queued: usize,
    stderr: VecDeque<u8>,
    indices: BTreeMap<String, usize>,
    retired: Retired,
    retained: usize,
    /// Only the active error published by the most recent history failure.
    /// Recovery must not erase an unrelated provider/cache error.
    history_error: Option<String>,
    login_recovery: Option<String>,
    login_probe: Option<login_probe::Probe>,
    dirty: bool,
    activity: ActivityState,
    /// Whether the provider was taking prompts when activity was last published.
    ready: bool,
    prompt_available: bool,
    /// Whether the courier could start a turn when activity was last published.
    courier_available: bool,
    /// Whether the courier could steer the running turn when activity was
    /// last published.
    courier_steers: bool,
    attention: TurnAttention,
    execution: execution::Tracker,
    attention_baselined: bool,
    waiting_fingerprint: Option<String>,
    /// The schedule last published with [`Update::Schedule`], in full, so a
    /// frame that leaves it alone costs one comparison.
    published_schedule: super::Schedule,
    published_error: Option<String>,
    last_present: Instant,
    first_frame: bool,
    stdout_noise: Option<fn(&[u8]) -> EmbeddedFrame>,
    started: Instant,
    startup: StartupBudget,
    write_started: Option<Instant>,
    #[cfg(any(test, feature = "test-support"))]
    idle_frame_buffer_capacity: Arc<AtomicUsize>,
}

/// How long an unfinished initialization may go without a valid frame, and
/// how long frames can keep extending it.
#[derive(Clone, Copy, Debug)]
pub(super) struct StartupBudget {
    pub(super) renewal: Duration,
    pub(super) limit: Duration,
}

impl StartupBudget {
    pub(super) const PRODUCTION: Self = Self {
        renewal: IO_TIMEOUT,
        limit: STARTUP_LIMIT,
    };

    /// Each valid frame earns a fresh `renewal`, up to `limit` overall.
    fn expired(self, started: Instant, last_progress: Instant, now: Instant) -> bool {
        now.duration_since(last_progress) > self.renewal || now.duration_since(started) > self.limit
    }

    #[cfg(not(any(test, feature = "test-support")))]
    fn current() -> Self {
        Self::PRODUCTION
    }

    /// The budget a test scoped to its own thread, so real-pipe deadline
    /// tests need not wait out the production deadlines.
    #[cfg(any(test, feature = "test-support"))]
    fn current() -> Self {
        TEST_STARTUP_BUDGET.get()
    }

    /// Apply this budget to protocol actors started on this thread until
    /// the guard drops.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use = "the budget applies only while the guard lives"]
    pub(super) fn scope(self) -> impl Drop {
        struct Restore(StartupBudget);
        impl Drop for Restore {
            fn drop(&mut self) {
                TEST_STARTUP_BUDGET.set(self.0);
            }
        }
        Restore(TEST_STARTUP_BUDGET.replace(self))
    }
}

/// Shorten the quiet startup interval for providers launched on the fixture's
/// thread while using the production actor and transport.
#[cfg(any(test, feature = "test-support"))]
#[must_use = "the budget applies only while the guard lives"]
pub fn scope_provider_startup_budget_for_test(renewal: Duration) -> impl Drop {
    StartupBudget {
        renewal,
        ..StartupBudget::PRODUCTION
    }
    .scope()
}

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    static TEST_STARTUP_BUDGET: std::cell::Cell<StartupBudget> =
        const { std::cell::Cell::new(StartupBudget::PRODUCTION) };
}

/// A provider that exited without being asked to, naming memory exhaustion
/// when the provider's cgroup shows the system ended it for that.
fn exit_report(child: &ChildGuard, status: std::process::ExitStatus) -> String {
    use std::os::unix::process::ExitStatusExt;
    let exited = format!("{}{status}", super::failure::PROVIDER_EXITED);
    let Some(scope) = child.scope.as_ref() else {
        return exited;
    };
    let killer = (status.signal() == Some(libc::SIGKILL))
        .then(|| scope.provider_killer())
        .flatten();
    match killer {
        Some(killer) => memory_exit_report(killer, !scope.keeps_commands_apart(), &exited),
        None => exited,
    }
}

fn memory_exit_report(
    killer: crate::daemon::process_scope::Killer,
    shared_scope: bool,
    detail: &str,
) -> String {
    use crate::daemon::process_scope::Killer;
    let reason = match killer {
        Killer::Oomd if shared_scope => "systemd-oomd ended it and the commands it was running.",
        Killer::Oomd => "systemd-oomd ended it.",
        Killer::Kernel => "The kernel's out-of-memory killer ended it.",
    };
    format!(
        "{} {reason} {detail}",
        super::failure::PROVIDER_OUT_OF_MEMORY
    )
}

/// One notice for the commands memory exhaustion stopped since the last
/// check. `earlier` were stopped before them since the agent started: a retried
/// command stopped again still gets a notice of its own.
fn command_stop_report(
    stops: &[crate::daemon::process_scope::CommandStop],
    earlier: usize,
) -> String {
    use crate::daemon::process_scope::Killer;
    let mut killers = Vec::new();
    for stop in stops {
        let by = match stop.killer {
            Killer::Oomd => "systemd-oomd",
            Killer::Kernel => "the kernel's out-of-memory killer",
        };
        if !killers.contains(&by) {
            killers.push(by);
        }
    }
    // It opens a sentence; systemd-oomd keeps its own lower case.
    let by = killers.join(" and ");
    let by = match by.strip_prefix("the ") {
        Some(rest) => format!("The {rest}"),
        None => by,
    };
    let what = match stops.len() {
        1 => "it".to_owned(),
        count => format!("{count} commands"),
    };
    let processes = match stops.iter().map(|stop| stop.processes).sum::<Option<u64>>() {
        Some(1) => " (1 process)".to_owned(),
        Some(count) => format!(" ({count} processes)"),
        None => String::new(),
    };
    let mut report = format!(
        "{} {by} ended {what}{processes}; the agent carried on.",
        super::failure::COMMAND_OUT_OF_MEMORY
    );
    if earlier > 0 {
        report.push_str(&format!(
            " Commands stopped for memory since the agent started: {}.",
            earlier + stops.len()
        ));
    }
    report
}

/// Append the most recent skipped stdout line, which often names the real cause.
fn with_ignored_output(message: &str, ignored: &Option<String>) -> String {
    match ignored {
        Some(preview) => format!("{message}. Last ignored output: {preview}"),
        None => message.to_owned(),
    }
}

struct TurnAttention {
    key: String,
    settled: bool,
    started: bool,
    adopted: bool,
}

impl Default for TurnAttention {
    fn default() -> Self {
        Self {
            key: uuid::Uuid::new_v4().to_string(),
            settled: false,
            started: false,
            adopted: false,
        }
    }
}

impl TurnAttention {
    fn start(&mut self) {
        *self = Self::default();
        self.started = true;
    }

    fn apply(&mut self, event: &Event) -> Option<crate::notifications::Evidence> {
        match event {
            Event::TurnStarted => self.start(),
            Event::TurnAdopted => {
                *self = Self {
                    adopted: true,
                    ..Self::default()
                };
            }
            Event::Reset { .. } => *self = Self::default(),
            Event::TurnSettled => self.settled = true,
            Event::TurnFinished { key, outcome } => {
                if std::mem::take(&mut self.adopted) {
                    // Scalar idle or thread loss alone cannot finish a turn
                    // whose start this connection did not observe.
                    self.started = true;
                    self.settled = true;
                }
                return Some(crate::notifications::Evidence {
                    key: key.clone().unwrap_or_else(|| self.key.clone()),
                    kind: *outcome,
                });
            }
            _ => {}
        }
        None
    }

    fn finish(&self, state: &mut Snapshot, at: Option<u64>) -> bool {
        let activity = state.activity();
        if activity == ActivityState::Working || activity.waits_on_user() {
            // Providers can announce a background task in a later frame than
            // the parent's settlement. Its eventual finish must replace the
            // earlier idle time, rather than merely reveal it again.
            return state.finished_at.take().is_some();
        }
        if self.started
            && self.settled
            && state.activity() == ActivityState::Idle
            && state.finished_at.is_none()
        {
            state.finished_at = at;
            return at.is_some();
        }
        false
    }
}
/// Why an interrupt that would also stop background subagents was refused.
fn interrupt_refusal(affected: &super::Held<'_>) -> String {
    format!(
        "Interrupting would also stop {}. {} Use --including-subagents to permit this, or stop {} in the app first.",
        affected.count(),
        affected.detail(),
        affected.where_to_stop()
    )
}

/// Why a close that requires an idle conversation left it open. Subagents
/// that hold a conversation whose turn has ended leave it looking finished,
/// so they are named along with how to let them go.
fn idle_close_refusal(readiness: UpdateReadiness, state: &Snapshot) -> String {
    let hold = state.work_hold();
    match readiness {
        UpdateReadiness::Busy if !hold.turn && !hold.subagents.is_empty() => {
            let held = hold.subagents();
            format!(
                "{} Stop {} in the conversation to let it close.",
                held.detail(),
                held.where_to_stop()
            )
        }
        UpdateReadiness::Busy => {
            "The conversation is busy or waiting for an answer, so it was left open.".into()
        }
        UpdateReadiness::Unready | UpdateReadiness::Idle => {
            "The conversation's provider still has work in flight, so it was left open. Try again in a moment.".into()
        }
    }
}

fn active_parent_turn(state: &Snapshot) -> Option<u64> {
    (state.parent_turn_active && state.turn_accepted() && !state.exited)
        .then_some(state.turn_generation)
}

/// Parent admission deliberately excludes aggregate background-child activity.
fn accepts_prompt(state: &Snapshot) -> bool {
    state.ready && !state.busy && !state.waiting && !state.exited && state.requests.is_empty()
}

/// Whether the courier may start a turn: the conversation takes a prompt,
/// and the provider holds nothing the person queued, which goes first.
fn accepts_courier(state: &Snapshot) -> bool {
    accepts_prompt(state) && state.queued_messages.is_empty()
}

/// Whether the courier may steer messages into the running turn: its agent
/// takes messages mid-turn, and the turn waits on nothing the person must
/// answer, with nothing the person queued, which goes first. A turn that
/// answers a correlated run is refused on the actor, which alone knows it.
fn accepts_courier_steer(state: &Snapshot) -> bool {
    state.ready
        && state.busy
        && !state.waiting
        && !state.exited
        && state.requests.is_empty()
        && state.queued_messages.is_empty()
        && state.capabilities.steer
}

fn recognize_prompts<'a>(
    messages: Option<&MailboxRecognizer>,
    items: impl Iterator<Item = &'a mut super::Item>,
) -> ReceiptLookup {
    let items =
        items.filter_map(|item| (!crate::chat::recognize_internal_prompt(item)).then_some(item));
    if let Some(messages) = messages {
        messages.recognize_history(items)
    } else {
        items.for_each(drop);
        ReceiptLookup::default()
    }
}

fn recognize_event(messages: Option<&MailboxRecognizer>, event: &mut Event) -> ReceiptLookup {
    match event {
        Event::Item(item) => recognize_prompts(messages, std::iter::once(item)),
        Event::History { items, .. } | Event::LatestHistory { items, .. } => {
            recognize_prompts(messages, items.iter_mut())
        }
        _ => ReceiptLookup::default(),
    }
}

#[derive(Clone)]
struct ReceiptRetries {
    pending: HashSet<String>,
    at: Option<Instant>,
    delay: Duration,
}

impl Default for ReceiptRetries {
    fn default() -> Self {
        Self {
            pending: HashSet::new(),
            at: None,
            delay: Self::INTERVAL,
        }
    }
}

impl ReceiptRetries {
    const INTERVAL: Duration = Duration::from_secs(1);
    const MAX_INTERVAL: Duration = Duration::from_secs(32);

    fn defer(&mut self, ids: impl IntoIterator<Item = String>) {
        self.pending.extend(ids);
        if !self.pending.is_empty() {
            self.at
                .get_or_insert_with(|| Instant::now() + Self::INTERVAL);
        }
    }

    fn observe_lookup(&mut self, lookup: ReceiptLookup, now: Instant) {
        self.defer(lookup.pending);
        if lookup.succeeded && !self.pending.is_empty() {
            self.delay = Self::INTERVAL;
            self.at = Some(now);
        }
    }

    fn poll_timeout(&self, timeout: i32, now: Instant) -> i32 {
        Actor::poll_timeout_at(timeout, self.at, now)
    }

    fn reschedule(&mut self, now: Instant, stalled: bool) {
        self.delay = if stalled && !self.pending.is_empty() {
            (self.delay * 2).min(Self::MAX_INTERVAL)
        } else {
            Self::INTERVAL
        };
        self.at = (!self.pending.is_empty()).then(|| now + self.delay);
    }
}

impl Actor {
    fn poll_timeout_at(timeout: i32, deadline: Option<Instant>, now: Instant) -> i32 {
        let Some(at) = deadline else { return timeout };
        let delay = at.saturating_duration_since(now);
        let millis = delay.as_nanos().div_ceil(1_000_000);
        let retry = i32::try_from(millis).unwrap_or(i32::MAX);
        if timeout < 0 {
            retry
        } else {
            timeout.min(retry)
        }
    }

    fn retry_receipts(&mut self) {
        if self
            .receipt_retries
            .at
            .is_some_and(|at| Instant::now() >= at)
        {
            let stalled = !self.retry_receipt_batch();
            self.receipt_retries.reschedule(Instant::now(), stalled);
        }
    }

    fn finish_receipt_retries(&mut self) {
        // Try each pending batch while the cache and receipts are readable.
        // A locked database must cost at most one wait during shutdown.
        while !self.receipt_retries.pending.is_empty() {
            if !self.retry_receipt_batch() {
                break;
            }
        }
    }

    /// Whether the batch finished without a read or write failure.
    fn retry_receipt_batch(&mut self) -> bool {
        match self.retry_receipts_inner() {
            Ok(complete) => complete,
            Err(error) => {
                tracing::debug!(%error, "could not update courier prompts in the transcript cache");
                false
            }
        }
    }

    fn retry_receipts_inner(&mut self) -> Result<bool, String> {
        let Some(messages) = &self.messages else {
            self.receipt_retries.pending.clear();
            return Ok(true);
        };
        let reader = self
            .store
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .reader();
        let mut checked = Vec::new();
        let mut items = match reader.receipt_candidates(&self.receipt_retries.pending, &mut checked)
        {
            Ok(items) => items,
            // A busy or unavailable cache may recover; keep the batch for
            // the backoff. Only an invalid cache drops it.
            Err(error @ (store::StoreError::Contended(_) | store::StoreError::Unavailable(_))) => {
                return Err(error.into());
            }
            Err(error) => {
                tracing::warn!(%error, "cannot read courier prompts in transcript cache");
                let settled = {
                    let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
                    let pending = state.notification_preview.pending_receipt().is_some();
                    if pending {
                        Arc::make_mut(&mut state.notification_preview).settle_receipt(None);
                    }
                    pending
                };
                if settled {
                    // Watchers must stop showing the awaiting label.
                    self.touch();
                    self.publish_activity();
                }
                self.receipt_retries.pending.clear();
                return Ok(true);
            }
        };
        let lookup = messages.recognize_history(&mut items);
        // Only the actor commits provider items. The transcript may move
        // while receipts are checked, but the cached rows keep their IDs.
        let store = self.store.clone();
        let mut store = store.lock().unwrap_or_else(|p| p.into_inner());
        let mut changed = false;
        let result = items
            .into_iter()
            .filter(|item| matches!(item.content, ItemContent::Delivery { .. }))
            .try_for_each(|item| {
                changed |= store.replace_recognized_receipt(item)?;
                Ok::<_, String>(())
            });
        if result.is_ok() {
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(id) = state.notification_preview.pending_receipt()
                && checked.iter().any(|checked| checked == id)
                && !lookup.pending.iter().any(|pending| pending == id)
            {
                let delivery = store.recognized_receipt_content(id);
                Arc::make_mut(&mut state.notification_preview).settle_receipt(delivery.as_ref());
                changed = true;
            }
        }
        if changed {
            // The replacement must enter the window at its new generation.
            self.touch();
        }
        drop(store);
        if changed {
            self.publish_activity();
        }
        result?;
        for id in checked {
            self.receipt_retries.pending.remove(&id);
        }
        let complete = lookup.pending.is_empty();
        self.receipt_retries.pending.extend(lookup.pending);
        Ok(complete)
    }

    fn metadata_poll(&self, timeout: i32) -> ([libc::pollfd; 2], i32) {
        let now = Instant::now();
        let wake = self.adapter.metadata_wake().unwrap_or_default();
        let watches = wake.watches.map(|watch| libc::pollfd {
            fd: watch.map_or(-1, |fd| fd.as_raw_fd()),
            events: libc::POLLIN,
            revents: 0,
        });
        let timeout = self.receipt_retries.poll_timeout(timeout, now);
        (watches, Self::poll_timeout_at(timeout, wake.retry_at, now))
    }

    fn refresh_metadata(&mut self, changed: bool) -> Result<(), String> {
        if let Some(wake) = self.adapter.metadata_wake()
            && (changed || wake.retry_at.is_some_and(|at| at <= Instant::now()))
            && let Some(step) = self.adapter.refresh_metadata()
        {
            self.step(step)?;
        }
        Ok(())
    }

    /// A history reader owns no process, network connection, or execution
    /// authority. It keeps the ordinary bounded store and paging contract.
    fn run_history(&mut self, initial: Step) -> Result<(), String> {
        if !initial.writes.is_empty() {
            return Err("History initialization attempted a provider write".into());
        }
        self.step(initial)?;
        // The host may be waiting for this read-only frame to settle even
        // when nobody is subscribed to its presentation.
        (self.notify)(Update::Presentation);
        while !self.stop.load(Ordering::Acquire) {
            let idle_close_granted = self.drain_commands(false)?;
            if !self.pending.is_empty() {
                return Err("History reader attempted a provider write".into());
            }
            self.retry_receipts();
            if self.dirty && self.visible.load(Ordering::Acquire) {
                self.dirty = false;
                (self.notify)(Update::Presentation);
            }
            self.publish_resident_metadata();
            if idle_close_granted || !self.incoming.is_empty() {
                continue;
            }
            let ([first, second], timeout) = self.metadata_poll(-1);
            let mut fds = [
                libc::pollfd {
                    fd: self.wake.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
                first,
                second,
            ];
            // SAFETY: poll receives initialized entries held by this actor.
            if unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, timeout) } < 0 {
                let error = std::io::Error::last_os_error();
                if error.kind() != std::io::ErrorKind::Interrupted {
                    return Err(error.to_string());
                }
            }
            let mut buffer = [0; 64];
            while self.wake.read(&mut buffer).is_ok_and(|n| n != 0) {}
            self.refresh_metadata(fds[1..].iter().any(|fd| fd.revents != 0))?;
        }
        Ok(())
    }
    /// Replaces the provider process with one launched for `restart`'s mode,
    /// which resumes the same conversation. The handle, transcript and
    /// subscribers stay; only the process and its adapter are new.
    fn restart_provider(
        &mut self,
        spec: &mut ProcessSpec,
        restart: super::protocol::ProviderRestart,
        wake: Option<UnixStream>,
        provider_process: &Mutex<Option<crate::daemon::holder_registry::Process>>,
    ) -> Result<Step, String> {
        let mut arguments = spec.arguments.clone();
        let applied = restart.apply(&mut arguments);
        let super::protocol::ProviderRestart {
            adapter, initial, ..
        } = restart;
        // The new adapter holds the conversation's queue from here, so a
        // failure below leaves it for the exited actor's recovery.
        self.adapter = adapter;
        applied?;
        // The old process stops before a new one opens the same
        // conversation: its input has closed, so it may finish writing the
        // conversation first. A guard that cannot prove it stopped stays
        // here, so the actor's teardown reports it.
        if let Some(child) = self.child.as_mut() {
            child
                .observe_exit_within(RESTART_EXIT_GRACE)
                .and_then(|_| child.terminate())
                .map_err(|error| {
                    format!(
                        "The provider could not be stopped to change its permission mode: {error}"
                    )
                })?;
        }
        self.stdout_reserve = None;
        spec.arguments = arguments;
        self.output.clear();
        self.scanned = 0;
        self.pending.clear();
        self.offset = 0;
        self.queued = 0;
        self.stderr.clear();
        self.first_frame = false;
        self.output_read = false;
        self.write_started = None;
        self.started = Instant::now();
        let child = spawn_provider(spec, &self.stop, wake, self.adapter.needs_private_temp())?
            .ok_or("Provider process unavailable")?;
        *provider_process.lock().unwrap_or_else(|p| p.into_inner()) = Some(
            crate::daemon::holder_registry::Process::read(child.child.id() as i32)
                .map_err(|error| error.to_string())?,
        );
        self.child = Some(child);
        *self
            .provider_policy
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = ProviderPolicy::of(self.adapter.as_ref());
        Ok(initial)
    }

    fn run(&mut self, initial: Step) -> Result<(), String> {
        let child = self.child.as_mut().ok_or("Provider process unavailable")?;
        let exit_fd = child.identity.exit_readiness().as_raw_fd();
        let mut stdin = child
            .child
            .stdin
            .take()
            .ok_or("Provider stdin unavailable")?;
        let stdout = child
            .child
            .stdout
            .take()
            .ok_or("Provider stdout unavailable")?;
        let stderr = child
            .child
            .stderr
            .take()
            .ok_or("Provider stderr unavailable")?;
        // Every read and write of the provider's pipes below pokes the scope.
        if let Some(scope) = self.child.as_ref().and_then(|c| c.scope.as_ref()) {
            scope.reports_activity();
        }
        nonblocking(&stdin)?;
        nonblocking(&stdout)?;
        nonblocking(&stderr)?;
        self.stdout_reserve = std::os::fd::AsFd::as_fd(&stdout)
            .try_clone_to_owned()
            .ok()
            .map(std::fs::File::from);
        let mut stdout = stdout.take(u64::MAX);
        let mut stderr = stderr.take(u64::MAX);
        self.step(initial)?;
        let mut provider_exited = false;
        // A provider that exits closes its stdin before its exit is observable.
        // Keep the write error only as a fallback: the exit explains the failure.
        let mut stdin_closed: Option<String> = None;
        let mut closing = None;
        let mut partial_started = None;
        let mut interrupt_sent = false;
        let mut interrupt_held = false;
        let mut interrupt_error = String::new();
        let mut garbage_lines = 0usize;
        let mut garbage_total = 0u64;
        let mut last_ignored = None;
        let mut startup_progress = self.started;
        let mut metadata_changed = false;
        loop {
            if !provider_exited && self.stop.load(Ordering::Acquire) {
                if closing.is_none() {
                    closing = Some(Instant::now());
                }
                // A provider that holds only a courier message, for a turn
                // it has yet to start, is closed as it is: no turn to stop.
                let courier_only = self.adapter.busy_only_for_courier();
                let busy = self.state.lock().unwrap_or_else(|p| p.into_inner()).busy;
                if busy && !courier_only && !interrupt_sent && self.pending.is_empty() {
                    match self.adapter.command(Command::Interrupt) {
                        Ok(step) => {
                            // A provider that names a turn only once it has
                            // started holds the stop until then, and sends it
                            // as it drains.
                            interrupt_held = self.adapter.held_stop() == HeldStop::Waiting;
                            self.step(step)?;
                            interrupt_sent = true;
                        }
                        // A just-submitted turn may not have its provider ID yet.
                        // Continue draining until it can be interrupted or the deadline expires.
                        Err(error) => interrupt_error = error,
                    }
                }
                // Keep draining while a settled turn's outcome is pending,
                // so a matching reply still has a chance to confirm Stop.
                let settled = self.pending.is_empty()
                    && (courier_only || !self.state.lock().unwrap_or_else(|p| p.into_inner()).busy);
                if settled && !self.adapter.outcome_pending() {
                    return Ok(());
                }
                if closing.is_some_and(|at: Instant| at.elapsed() > super::INTERRUPT_TIMEOUT) {
                    if settled {
                        return Err("The provider settled its turn but did not acknowledge the interruption within 30 seconds, so whether the turn was cancelled is unconfirmed".into());
                    }
                    let reason = match (interrupt_held, self.adapter.held_stop()) {
                        (true, HeldStop::Waiting) => {
                            " (the provider had not yet started the turn to stop)".to_owned()
                        }
                        (true, HeldStop::Sent) => {
                            " (the stop was sent once the turn started)".to_owned()
                        }
                        (true, _) => {
                            " (no stop was sent: the provider refused or had already finished the turn)"
                                .to_owned()
                        }
                        (false, _) if interrupt_error.is_empty() => String::new(),
                        (false, _) => format!(" ({interrupt_error})"),
                    };
                    return Err(format!(
                        "Provider interruption was not confirmed within 30 seconds{reason}; backend work may still be active. Inspect exact provider session before recovery"
                    ));
                }
            }
            let idle_close_granted = self.drain_commands(provider_exited || closing.is_some())?;
            // Parse every frame that already arrived. Gating this on an empty stdin
            // queue froze streaming for a whole turn against any provider that reads
            // stdin only between turns, then killed the session by blaming its
            // framing; a stalled write has its own `write_started` deadline below.
            let mut frames_ready = false;
            let mut parsed = 0usize;
            let mut consumed = 0;
            loop {
                let unread = &self.output[consumed..];
                let Some(newline) = next_newline(unread, &mut self.scanned) else {
                    break;
                };
                if newline == 0 {
                    consumed += 1;
                    self.scanned = 0;
                    continue;
                }
                if parsed == FRAMES_PER_POLL {
                    frames_ready = true;
                    break;
                }
                let line = &unread[..newline];
                let frame = match serde_json::from_slice(line) {
                    Ok(frame) => {
                        garbage_lines = 0;
                        Some(frame)
                    }
                    Err(error) => {
                        let Some(embedded_frame) = self.stdout_noise else {
                            return Err(format!(
                                "Unsupported provider stdout (expected JSON-lines): {error}"
                            ));
                        };
                        let preview = super::protocol::diagnostic_preview(line, 200);
                        match embedded_frame(line) {
                            EmbeddedFrame::Absent => {}
                            EmbeddedFrame::Present => {
                                return Err(format!(
                                    "The agent printed other text inside one of its conversation messages, so the conversation could not continue. This usually comes from a wrapper script or shell startup file. Output: {preview}"
                                ));
                            }
                            EmbeddedFrame::Unchecked => {
                                return Err(format!(
                                    "Unsupported provider stdout (expected JSON-lines): {error}. Output: {preview}"
                                ));
                            }
                        }
                        garbage_lines += 1;
                        garbage_total = garbage_total.saturating_add(1);
                        if garbage_total <= 3 || garbage_total.is_power_of_two() {
                            tracing::warn!(
                                consecutive = garbage_lines,
                                ignored_total = garbage_total,
                                "Skipping non-JSON provider stdout line"
                            );
                        }
                        if garbage_lines >= 8 {
                            return Err(format!(
                                "The agent printed 8 lines in a row that are not part of the conversation, so it was stopped. This usually comes from a wrapper script or shell startup file. Last output: {preview}"
                            ));
                        }
                        last_ignored = Some(preview);
                        None
                    }
                };
                consumed += newline + 1;
                self.scanned = 0;
                // Let a prompt-ready step release the allocation immediately
                // when it consumes the last frame. Clearing moves no bytes.
                if consumed == self.output.len() {
                    self.output.clear();
                    consumed = 0;
                }
                partial_started = None;
                parsed += 1;
                let Some(frame) = frame else {
                    continue;
                };
                self.first_frame = true;
                let step = self.adapter.receive(frame)?;
                self.provider_step(step)?;
                startup_progress = Instant::now();
            }
            // Move any unread suffix once per poll. `scanned` is already
            // relative to this suffix, including when it holds a partial line.
            if consumed != 0 {
                self.output.drain(..consumed);
            }
            if self.output.len() > FRAME_LIMIT {
                return Err("Provider stdout frame exceeds 32 MiB".into());
            }
            // A complete reply already in the buffer can still settle its
            // outcome, even if it takes another pass to reach it.
            if !frames_ready {
                let now = Instant::now();
                while let Some(step) = self.adapter.expire_outcome(now) {
                    self.provider_step(step)?;
                }
                if self
                    .adapter
                    .observation_deadline()
                    .is_some_and(|at| at <= now)
                    && let Some(step) = self.adapter.observe(now)
                {
                    self.provider_step(step)?;
                }
            }
            if !frames_ready
                && !provider_exited
                && stdout.limit() != 0
                && closing.is_none()
                && let Some(event) = self
                    .login_probe
                    .as_mut()
                    .and_then(login_probe::Probe::completed)
            {
                #[cfg(test)]
                let recovered = matches!(event, Event::LoginRecovered { .. });
                self.apply(event);
                #[cfg(test)]
                (self.notify)(Update::LoginVerificationFinished { recovered });
            }
            // A command or provider frame from the same poll can start a
            // turn or carry the very record the metadata watch discovered.
            if !frames_ready {
                self.refresh_metadata(std::mem::take(&mut metadata_changed))?;
            }
            // A permission mode the process can only take at launch restarts
            // it, once nothing is in flight to it or from it.
            if !frames_ready
                && !provider_exited
                && closing.is_none()
                && stdin_closed.is_none()
                && self.pending.is_empty()
                && self.output.is_empty()
                && !self.stop.load(Ordering::Acquire)
                && let Some(restart) = self.adapter.take_restart()
            {
                match restart {
                    Ok(restart) => {
                        self.restart = Some(restart);
                        return Ok(());
                    }
                    // The process stays in its mode; what was queued behind
                    // the turn the change waited on goes now.
                    Err(message) => self.provider_step(Step {
                        events: vec![Event::Error {
                            message,
                            fatal: false,
                        }],
                        ..Step::default()
                    })?,
                }
            }
            // Only a genuinely incomplete line is on the framing deadline.
            if provider_exited || frames_ready || self.output.is_empty() {
                partial_started = None;
            } else {
                let since = partial_started.get_or_insert_with(Instant::now);
                if since.elapsed() > IO_TIMEOUT {
                    return Err(with_ignored_output(
                        "Provider JSON frame remained incomplete or blocked for 30 seconds",
                        &last_ignored,
                    ));
                }
            }
            // Apply complete frames before settling. If only stdout closed,
            // preserve the grace period for a provider that is still exiting.
            let output_ended = if provider_exited {
                stdout.limit() == 0 && stderr.limit() == 0
            } else {
                stdout.limit() == 0 && (self.pending.is_empty() || stdin_closed.is_some())
            };
            if output_ended && !frames_ready {
                if !self.output.is_empty() {
                    return Err(with_ignored_output(
                        "Provider ended with an incomplete JSON line",
                        &last_ignored,
                    ));
                }
                // A courier can retry only with physical EOF. Exhausting the
                // snapshot alone does not prove every writer closed.
                self.output_read =
                    !provider_exited || matches!(stdout.get_mut().read(&mut [0]), Ok(0));
                if let Some(status) = self
                    .child
                    .as_mut()
                    .ok_or("Provider process unavailable")?
                    .observe_exit_within(PROTOCOL_EXIT_GRACE)
                    .map_err(|error| error.to_string())?
                {
                    if status.success() {
                        if closing.is_none()
                            && !self.stop.load(Ordering::Acquire)
                            && self.adapter.initialization_pending()
                        {
                            return Err(with_ignored_output(
                                "Provider exited before completing initialization",
                                &last_ignored,
                            ));
                        }
                        // A clean exit still lost any input it never read,
                        // unless all it left unread was the adapter's own
                        // requests for display data.
                        if self.pending.iter().any(|write| !write.expendable) {
                            return Err(stdin_closed.unwrap_or_else(|| {
                                "Provider exited before accepting queued input".into()
                            }));
                        }
                        return Ok(());
                    }
                    let report = exit_report(
                        self.child.as_ref().ok_or("Provider process unavailable")?,
                        status,
                    );
                    return Err(with_ignored_output(&report, &last_ignored));
                }
                return Err(with_ignored_output(
                    "Provider closed its protocol stream; process terminated to avoid an unobservable writer",
                    &last_ignored,
                ));
            }
            if !provider_exited
                && (!self.first_frame || self.adapter.initialization_pending())
                && self
                    .startup
                    .expired(self.started, startup_progress, Instant::now())
            {
                return Err(with_ignored_output(
                    if self.first_frame {
                        "Provider initialization timed out before the provider reported it was ready"
                    } else {
                        "Provider initialization timed out without a JSON protocol frame"
                    },
                    &last_ignored,
                ));
            }
            if !provider_exited
                && self
                    .write_started
                    .is_some_and(|at| at.elapsed() > IO_TIMEOUT)
            {
                return Err(
                    stdin_closed.unwrap_or_else(|| "Provider stdin stalled for 30 seconds".into())
                );
            }
            if !self.stop.load(Ordering::Acquire)
                && !provider_exited
                && stdin_closed.is_none()
                && stdout.limit() != 0
                && !frames_ready
                && self.pending.is_empty()
                && self.visible.load(Ordering::Acquire)
                && let Some(step) = self.adapter.refresh_visible_context(&|| {
                    self.retained_observer
                        .as_ref()
                        .is_none_or(|observer| (observer.connected)())
                        && self.visible.load(Ordering::Acquire)
                })
            {
                self.step(step)?;
            }
            self.retry_receipts();
            if self.dirty
                && self.visible.load(Ordering::Acquire)
                && self.last_present.elapsed() >= PRESENT_INTERVAL
            {
                self.dirty = false;
                self.last_present = Instant::now();
                (self.notify)(Update::Presentation);
            }
            self.publish_resident_metadata();
            if idle_close_granted {
                // Process the stop on the next pass without waiting for a wake.
                continue;
            }
            let timeout = if provider_exited
                || frames_ready
                || (self.queued <= QUEUE_BACKPRESSURE && !self.incoming.is_empty())
            {
                0
            } else if self.dirty && self.visible.load(Ordering::Acquire) {
                50
            } else if !self.first_frame
                || self.adapter.initialization_pending()
                || !self.output.is_empty()
                || self.write_started.is_some()
                || closing.is_some()
            {
                250
            } else {
                -1
            };
            let ([first, second], poll_timeout) = self.metadata_poll(timeout);
            let deadline = [
                self.adapter.outcome_deadline(),
                self.adapter.observation_deadline(),
            ]
            .into_iter()
            .flatten()
            .min();
            let poll_timeout = Self::poll_timeout_at(poll_timeout, deadline, Instant::now());
            let mut fds = [
                libc::pollfd {
                    fd: self.wake.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: if frames_ready || provider_exited || stdout.limit() == 0 {
                        -1
                    } else {
                        stdout.get_ref().as_raw_fd()
                    },
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: if provider_exited || stderr.limit() == 0 {
                        -1
                    } else {
                        stderr.get_ref().as_raw_fd()
                    },
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: if provider_exited || self.pending.is_empty() || stdin_closed.is_some() {
                        -1
                    } else {
                        stdin.as_raw_fd()
                    },
                    events: libc::POLLOUT,
                    revents: 0,
                },
                first,
                second,
                libc::pollfd {
                    fd: if provider_exited { -1 } else { exit_fd },
                    events: libc::POLLIN,
                    revents: 0,
                },
                #[cfg(target_os = "macos")]
                libc::pollfd {
                    fd: self
                        .child
                        .as_ref()
                        .and_then(|child| child.descendants.as_ref())
                        .map_or(-1, |tracker| tracker.fd()),
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            // The -1 branch proves the parser drained every complete frame
            // and no partial line remains. It also covers a conversation
            // parked on a permission request, which cannot become prompt-ready.
            if timeout == -1 {
                self.reclaim_idle_frame_buffer();
            }
            if unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, poll_timeout) } < 0 {
                let error = std::io::Error::last_os_error();
                if error.kind() != std::io::ErrorKind::Interrupted {
                    return Err(error.to_string());
                }
            }
            let mut buffer = [0u8; 8192];
            #[cfg(target_os = "macos")]
            if fds[7].revents != 0
                && let Some(tracker) = self
                    .child
                    .as_mut()
                    .and_then(|child| child.descendants.as_mut())
            {
                // The tracker remembers incomplete observation. The provider
                // transport can continue, with teardown proof unavailable.
                let _ = tracker.observe();
            }
            if fds[6].revents != 0 {
                provider_exited = true;
                // The bounded drain replaces the late read used for a
                // provider we close ourselves. An inherited writer can stay
                // open without providing the EOF proof that read looks for.
                self.stdout_reserve = None;
                limit_to_buffered_pipe_bytes(&mut stdout)
                    .map_err(|error| format!("Provider stdout: {error}"))?;
                limit_to_buffered_pipe_bytes(&mut stderr)
                    .map_err(|error| format!("Provider stderr: {error}"))?;
            }
            if fds[0].revents != 0 {
                while self.wake.read(&mut buffer).is_ok_and(|n| n != 0) {}
            }
            self.report_command_stops();
            if !provider_exited
                && fds[3].revents != 0
                && let Some(write) = self.pending.front()
            {
                match stdin.write(&write.bytes[self.offset..]) {
                    Ok(0) => return Err("Provider closed stdin".into()),
                    Ok(n) => {
                        // Input can start a command before any output,
                        // such as a hook run on a submitted prompt.
                        self.poke_scope();
                        self.offset += n;
                        self.queued -= n;
                        if self.offset == write.bytes.len() {
                            if let Some(prompt) = &write.queued_turn {
                                self.adapter.queued_turn_written(prompt.request);
                            }
                            self.pending.pop_front();
                            self.offset = 0;
                            self.write_started = if self.pending.is_empty() {
                                None
                            } else {
                                Some(Instant::now())
                            };
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                    // The provider closed its input, ordinarily by exiting.
                    // Its exit status and any final frames explain the
                    // failure instead of EPIPE.
                    // Nobody waits on the adapter's own requests for display
                    // data, so they no longer hold the actor busy either.
                    Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => {
                        self.drop_expendable_writes();
                        stdin_closed = Some(format!("Provider stdin: {e}"));
                    }
                    Err(e) => return Err(format!("Provider stdin: {e}")),
                }
            }
            // Drain the current batch before appending more stdout. A
            // continuous stream of short frames could otherwise keep an
            // outcome waiting indefinitely.
            if !frames_ready && (fds[1].revents != 0 || (provider_exited && stdout.limit() != 0)) {
                let available = buffer.len().min(FRAME_LIMIT + 1 - self.output.len());
                match stdout.read(&mut buffer[..available]) {
                    Ok(0) => stdout.set_limit(0),
                    Ok(n) => {
                        reserve_frame(&mut self.output, n)?;
                        self.output.extend_from_slice(&buffer[..n]);
                        // Output often announces a command: move it soon.
                        self.poke_scope();
                    }
                    Err(e) if !provider_exited && e.kind() == std::io::ErrorKind::WouldBlock => {}
                    Err(e) => return Err(format!("Provider stdout: {e}")),
                }
            }
            if fds[2].revents != 0 || (provider_exited && stderr.limit() != 0) {
                match stderr.read(&mut buffer) {
                    Ok(0) => stderr.set_limit(0),
                    Ok(n) => {
                        self.poke_scope();
                        for byte in &buffer[..n] {
                            if self.stderr.len() == 16384 {
                                self.stderr.pop_front();
                            }
                            self.stderr.push_back(*byte);
                        }
                    }
                    Err(e) if !provider_exited && e.kind() == std::io::ErrorKind::WouldBlock => {}
                    Err(e) => return Err(format!("Provider stderr: {e}")),
                }
            }
            metadata_changed |= fds[4..6].iter().any(|fd| fd.revents != 0);
        }
    }
    /// Forgets the queued writes the provider can no longer read and nobody
    /// waits on: see [`Adapter::expendable_write`].
    fn drop_expendable_writes(&mut self) {
        // The front write may be partly sent, and only its rest is queued.
        let mut sent = self.offset;
        if self.pending.front().is_some_and(|write| write.expendable) {
            self.offset = 0;
        }
        let mut unsent = 0;
        self.pending.retain(|write| {
            let already = std::mem::take(&mut sent);
            if write.expendable {
                unsent += write.bytes.len() - already;
            }
            !write.expendable
        });
        self.queued -= unsent;
        if self.pending.is_empty() {
            self.write_started = None;
        }
    }
    /// The provider read input or wrote output, so it may be about to start
    /// a command: move it to a leaf of its own soon.
    fn poke_scope(&self) {
        if let Some(scope) = self.child.as_ref().and_then(|c| c.scope.as_ref()) {
            scope.poke();
        }
    }

    /// Say so when the system stopped one of the provider's commands
    /// because memory ran out. The provider is still running.
    fn report_command_stops(&mut self) {
        let stops = match self.child.as_ref().and_then(|child| child.scope.as_ref()) {
            Some(scope) => scope.take_command_stops(),
            None => return,
        };
        self.publish_command_stops(&stops);
    }

    fn publish_command_stops(&mut self, stops: &[crate::daemon::process_scope::CommandStop]) {
        if stops.is_empty() {
            return;
        }
        let message = command_stop_report(stops, self.command_stops);
        self.command_stops += stops.len();
        self.apply(Event::Error {
            message,
            fatal: false,
        });
    }

    /// Whether an answer given outside the conversation may go to the
    /// provider now: before its sender stopped waiting, while `expected` is
    /// pending exactly as read, and for that one request alone. Checked in
    /// the order the actor takes answers, so an answer given first in the
    /// conversation always wins.
    fn guard_answer(
        &self,
        expected: &crate::chat::Request,
        answer: Option<&Command>,
        expires_at_ms: u64,
        guard: AnswerGuard,
    ) -> Result<(), &'static str> {
        if crate::chat::now_ms().is_none_or(|now| now >= expires_at_ms) {
            return Err(guard.late);
        }
        let pending = self
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .requests
            .contains(expected);
        if !pending {
            return Err(crate::chat::REVIEW_SUPERSEDED);
        }
        // The provider's reading of the answer is the one that counts.
        if let Some(Command::Answer { action, .. }) = answer
            && self.adapter.answer_lasts(&expected.id, action)
        {
            return Err(guard.lasting);
        }
        Ok(())
    }

    /// Returns whether this batch granted an idle close.
    fn drain_commands(&mut self, closing: bool) -> Result<bool, String> {
        let mut idle_close_granted = false;
        for _ in 0..64 {
            // Backpressure applies to queued bytes, not to the mere existence of a
            // queued write: a provider that reads stdin only between turns keeps
            // `pending` non-empty for the whole turn, and refusing to drain there left
            // UI commands unacknowledged until the caller's 10 second timeout.
            if self.queued > QUEUE_BACKPRESSURE {
                break;
            }
            let Ok(request) = self.incoming.try_recv() else {
                break;
            };
            let (command, reply) = match request {
                CommandRequest::Actor(command, reply) => (command, reply),
                CommandRequest::CloseIfIdle(request) => {
                    if matches!(request.mode, IdleClose::Retirement { .. })
                        && !closing
                        && !self.stop.load(Ordering::Acquire)
                        && self
                            .native_holder
                            .as_ref()
                            .is_some_and(Holder::can_park_codex_on_idle)
                        && self.codex_parked_launch.is_some()
                        && {
                            let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
                            state.generation == request.generation
                                && self.update_readiness(&state) == UpdateReadiness::Idle
                        }
                    {
                        match self.adapter.inspect_idle_retirement() {
                            Ok(Some(step)) => self.step(step)?,
                            Ok(None) => {}
                            Err(error) => {
                                tracing::debug!(%error, "provider idle inspection failed")
                            }
                        }
                    }
                    idle_close_granted |= self.grant_idle_close(request, closing);
                    continue;
                }
            };
            let (command, effects) = match command {
                ActorCommand::RetainedProvider {
                    run,
                    command,
                    decline_only,
                    effects,
                } => (
                    ActorCommand::Provider {
                        run,
                        command,
                        decline_only,
                    },
                    Some(effects),
                ),
                command => (command, None),
            };
            let effects = InputEffects(effects);
            let refuse = |error| reply.send(Err(Rejection::Refused(error)));
            if closing || self.stop.load(Ordering::Acquire) {
                let _ = refuse("Chat is closing".into());
                continue;
            }
            if match &command {
                ActorCommand::CourierPrompt { .. } => self.adapter.compaction_pending(),
                ActorCommand::IdleCompact(_) => {
                    self.adapter.first_model_pending()
                        || self.adapter.compaction_admission_pending()
                }
                _ => false,
            } {
                let _ = refuse(COMPACTION_PENDING.into());
                continue;
            }
            let tracked_compaction = match &command {
                ActorCommand::IdleCompact(request) => *request,
                _ => None,
            };
            let interactive_prompt = matches!(
                &command,
                ActorCommand::Provider {
                    run: None,
                    command: Command::Prompt {
                        mode: super::PromptMode::Send,
                        ..
                    },
                    ..
                }
            );
            let scoped_interrupt = matches!(command, ActorCommand::InterruptTurn { .. });
            let reader_interrupt = matches!(
                command,
                ActorCommand::Provider {
                    run: None,
                    command: Command::Interrupt,
                    ..
                }
            );
            let interrupted_run = match &command {
                ActorCommand::Interrupt { run, .. } => *run,
                _ => None,
            };
            // A steer the agent refuses, such as one that reaches a turn
            // before the provider has named it, is the courier's to retry,
            // not the conversation's error.
            let courier_steer = matches!(
                command,
                ActorCommand::CourierPrompt {
                    entry: CourierEntry::Steer,
                    ..
                }
            );
            let mut written = None;
            let mut review_note = None;
            let (run, command) = match command {
                ActorCommand::RetainedProvider { .. } => {
                    unreachable!("retained inputs normalized above")
                }
                ActorCommand::Reviewed(review) => {
                    let crate::chat::ReviewedAnswer {
                        expected,
                        answer,
                        declines,
                        note,
                        expires_at_ms,
                    } = *review;
                    let guard = AnswerGuard {
                        late: crate::chat::REVIEW_LATE,
                        lasting: crate::chat::REVIEW_LASTING,
                    };
                    if let Err(reason) =
                        self.guard_answer(&expected, answer.as_ref(), expires_at_ms, guard)
                    {
                        let _ = refuse(reason.into());
                        continue;
                    }
                    // The provider's reading of the answer is the one that
                    // counts: the reviewer's note says what the answer does.
                    if let Some(Command::Answer { action, .. }) = &answer
                        && self.adapter.answer_declines(&expected.id, action) != declines
                    {
                        let _ = refuse(crate::chat::REVIEW_DECLINES_OTHERWISE.into());
                        continue;
                    }
                    match answer {
                        Some(answer) => {
                            review_note = Some(note);
                            (None, answer)
                        }
                        None => {
                            let _ = reply.send(self.record_note(note).map_err(Rejection::Refused));
                            continue;
                        }
                    }
                }
                ActorCommand::Pending(pending) => {
                    let crate::chat::PendingAnswer {
                        expected,
                        answer,
                        expires_at_ms,
                    } = *pending;
                    let guard = AnswerGuard {
                        late: crate::chat::ANSWER_LATE,
                        lasting: crate::chat::ANSWER_LASTING,
                    };
                    if let Err(reason) =
                        self.guard_answer(&expected, Some(&answer), expires_at_ms, guard)
                    {
                        let _ = refuse(reason.into());
                        continue;
                    }
                    // Nor a plan approved into a mode that edits unasked.
                    if let Command::Answer { action, .. } = &answer {
                        if !expected.answers_alone(action) {
                            let _ = refuse(crate::chat::ANSWER_LASTING.into());
                            continue;
                        }
                        // Only allowing or refusing this one request, as the
                        // provider reads the action: never one that ends
                        // the turn or that it reads neither way. A reading
                        // the provider gave when it asked and no longer
                        // gives is for a request it has let go of.
                        if self.adapter.plain_answer(&expected, action).is_none() {
                            let forgotten = self
                                .state
                                .lock()
                                .unwrap_or_else(|p| p.into_inner())
                                .request_readings
                                .get(&expected.id)
                                .is_some_and(|reading| reading.answers.contains_key(action));
                            let _ = refuse(if forgotten {
                                crate::chat::REVIEW_SUPERSEDED.into()
                            } else {
                                crate::chat::ANSWER_NOT_PLAIN.into()
                            });
                            continue;
                        }
                    }
                    (None, answer)
                }
                ActorCommand::PinnedLaunchDirectory(response) => {
                    let result = if let Some(holder) = self.native_holder.as_mut() {
                        holder.pinned_launch_directory()
                    } else if let Some(child) = self.child.as_ref() {
                        match child.observed_exit_status() {
                            Ok(None) => child
                                .directory
                                .as_ref()
                                .ok_or(
                                    "This provider has no original launch-directory descriptor"
                                        .to_owned(),
                                )
                                .and_then(|directory| {
                                    let identity =
                                        crate::agent_execution::DirectoryIdentity::from_metadata(
                                            &directory
                                                .metadata()
                                                .map_err(|error| error.to_string())?,
                                        );
                                    super::protocol::validate_launch_directory(
                                        directory, identity,
                                    )?;
                                    Ok((identity, directory.clone()))
                                }),
                            Ok(Some(_)) => Err("Original provider process has exited".into()),
                            Err(error) => {
                                Err(format!("Cannot prove original provider is live: {error}"))
                            }
                        }
                    } else {
                        Err("This provider has no live owned launch-directory descriptor".into())
                    };
                    let _ = response.send(result);
                    let _ = reply.send(Ok(()));
                    continue;
                }
                ActorCommand::Provider {
                    run,
                    command,
                    decline_only,
                } => {
                    if decline_only {
                        let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
                        let valid = match &command {
                            Command::Answer {
                                request_id, action, ..
                            } => {
                                state.requests.iter().any(|request| {
                                    request.id == *request_id
                                        && request.actions.iter().any(|choice| choice.id == *action)
                                }) && self.adapter.answer_declines(request_id, action)
                            }
                            _ => false,
                        };
                        if !valid {
                            let _ = refuse(NOT_A_DECLINE.into());
                            continue;
                        }
                    }
                    match command {
                        // The schedule the daemon keeps is shown as the
                        // provider's own, whatever the provider is doing.
                        Command::ShowSchedule(schedule) => {
                            let owned = self
                                .state
                                .lock()
                                .unwrap_or_else(|p| p.into_inner())
                                .capabilities
                                .stops_schedule;
                            if !owned {
                                let _ = refuse(crate::chat::SCHEDULE_UNOWNED.into());
                                continue;
                            }
                            self.apply(Event::Schedule(schedule));
                            let _ = reply.send(Ok(()));
                            continue;
                        }
                        // A scheduled run waits for the conversation, as the
                        // courier's messages do.
                        Command::RunScheduled { .. }
                            if run.is_some()
                                || self.adapter.compaction_pending()
                                || !accepts_courier(
                                    &self.state.lock().unwrap_or_else(|p| p.into_inner()),
                                ) =>
                        {
                            let _ = refuse(COURIER_BUSY.into());
                            continue;
                        }
                        command => (run, command),
                    }
                }
                ActorCommand::CourierPrompt {
                    text,
                    entry,
                    written: courier_written,
                } => {
                    written = courier_written;
                    let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
                    let refusal = match entry {
                        CourierEntry::Prompt => (!accepts_courier(&state)).then_some(COURIER_BUSY),
                        // Steered into a turn that answers a correlated run,
                        // a message would change the reply its caller waits
                        // for.
                        CourierEntry::Steer => {
                            (!self.courier_may_steer(&state)).then_some(COURIER_NOT_STEERABLE)
                        }
                    };
                    drop(state);
                    if let Some(refusal) = refusal {
                        let _ = refuse(refusal.into());
                        continue;
                    }
                    (None, handle::courier_command(text, entry))
                }
                ActorCommand::IdleCompact(_) => {
                    let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
                    if !accepts_courier(&state) {
                        let _ = refuse(COURIER_BUSY.into());
                        continue;
                    }
                    if !state.capabilities.compact {
                        let _ = refuse(COMPACT_UNSUPPORTED.into());
                        continue;
                    }
                    (None, Command::Compact)
                }
                ActorCommand::UpdateSource(update) => {
                    let SourceUpdate {
                        source,
                        execution_console,
                        paired_holder,
                    } = *update;
                    let result = self
                        .native_holder
                        .as_mut()
                        .ok_or("Native holder is unavailable".to_string())
                        .and_then(|holder| {
                            holder.update_source(source, execution_console, paired_holder)
                        });
                    let failed = result.is_err();
                    let _ = reply.send(result.map_err(Rejection::Unacknowledged));
                    // A partial control reply must never be reused.
                    if failed {
                        return Err("Native ownership update was not acknowledged".into());
                    }
                    continue;
                }
                interrupt @ (ActorCommand::Interrupt { .. }
                | ActorCommand::InterruptTurn { .. }) => {
                    let including_subagents = match interrupt {
                        ActorCommand::Interrupt {
                            run,
                            including_subagents,
                        } => {
                            if run.is_some_and(|run| self.execution.active() != Some(run)) {
                                let _ = refuse(RUN_NO_LONGER_ACTIVE.into());
                                continue;
                            }
                            including_subagents
                        }
                        ActorCommand::InterruptTurn { generation } => {
                            let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
                            if active_parent_turn(&state) != Some(generation)
                                || self.execution.active().is_some()
                            {
                                let _ = reply.send(Ok(()));
                                continue;
                            }
                            false
                        }
                        _ => unreachable!(),
                    };
                    if !including_subagents {
                        let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
                        let affected: Vec<_> = state
                            .subagents
                            .iter()
                            .filter(|agent| agent.stopped_by_interrupt(&state.capabilities))
                            .map(super::HeldSubagent::of)
                            .collect();
                        if !affected.is_empty() {
                            let _ = refuse(interrupt_refusal(&affected.iter().collect()));
                            continue;
                        }
                    }
                    (None, Command::Interrupt)
                }
                #[cfg(target_os = "macos")]
                ActorCommand::VerifyUpdateRelease => {
                    let result = self
                        .native_holder
                        .as_ref()
                        .ok_or_else(|| "Missing native holder".to_owned())
                        .and_then(super::native_holder::Holder::verify_update_release);
                    let _ = reply.send(result.map_err(Rejection::Refused));
                    continue;
                }
                ActorCommand::CheckUpdateReadiness(readiness) => {
                    let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
                    let _ = readiness.send(self.update_readiness(&state));
                    let _ = reply.send(Ok(()));
                    continue;
                }
            };
            if matches!(
                command,
                Command::LoadEarlier | Command::LoadLater | Command::Refresh | Command::Seek { .. }
            ) {
                match page_command(&self.store, &command) {
                    Ok(store::PageResult::Cached) => {
                        self.touch();
                        self.apply(Event::HistoryRecovered);
                        let _ = reply.send(Ok(()));
                        continue;
                    }
                    Ok(store::PageResult::AlreadyAtEdge) => {
                        self.touch();
                        let _ = reply.send(Ok(()));
                        continue;
                    }
                    Ok(store::PageResult::AskProvider) => {
                        self.touch();
                        // An earlier page asked for to fill the window is
                        // still on its way, and it answers the reader too:
                        // a second request would be refused as a second load.
                        if command == Command::LoadEarlier
                            && self
                                .state
                                .lock()
                                .unwrap_or_else(|p| p.into_inner())
                                .history_loading
                            && self
                                .store
                                .lock()
                                .unwrap_or_else(|p| p.into_inner())
                                .adopt_fill()
                        {
                            let _ = reply.send(Ok(()));
                            continue;
                        }
                    }
                    Err(error) => {
                        let _ = refuse(error);
                        continue;
                    }
                }
            }
            let login_recovery = if let Command::ResumeAfterLogin { failure, .. } = &command {
                let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
                // The adapter decides whether its own provider's sign-in
                // failed; this only refuses what is no sign-in failure at all.
                if state.error.as_ref() != Some(failure)
                    || !crate::agent::Provider::ALL
                        .into_iter()
                        .any(|provider| super::requires_sign_in(provider, failure))
                    || state.busy
                    || state.waiting
                    || !state.requests.is_empty()
                    || state.exited
                    || !state.ready
                {
                    let _ = refuse(
                        "The sign-in failure changed or the conversation is no longer idle".into(),
                    );
                    continue;
                }
                Some(failure.clone())
            } else {
                None
            };
            // A prompt made during a turn steers or queues into it; only one
            // made between turns starts a turn, and only that one may say the
            // conversation is waiting for it over what the provider last said.
            let starts_turn = matches!(
                &command,
                Command::Prompt { .. } | Command::RunScheduled { .. }
            ) && !self.state.lock().unwrap_or_else(|p| p.into_inner()).busy;
            // A scheduled run the provider refuses waits for the next idle
            // moment; the conversation has nothing to show for it.
            let scheduled_run = matches!(&command, Command::RunScheduled { .. });
            if run.is_some() {
                let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
                if matches!(&command, Command::Prompt { .. })
                    && (!accepts_prompt(&state) || self.adapter.compaction_pending())
                {
                    let _ = refuse(RUN_BUSY.into());
                    continue;
                }
            }
            let authorizes_work = match &command {
                Command::Prompt { .. }
                | Command::RunScheduled { .. }
                | Command::Compact
                | Command::Slash { .. }
                | Command::StartQueued { .. }
                | Command::SendQueuedNow
                | Command::Branch { .. }
                | Command::SetPermissionMode { .. } => true,
                Command::UpdatePermissionSettings { .. } => true,
                // No turn, but the provider still spends the account on it.
                Command::SideQuestion(_) => true,
                Command::Answer {
                    request_id, action, ..
                } => !self.adapter.answer_declines(request_id, action),
                _ => false,
            };
            if authorizes_work
                && let Some(context) = &self.launch_context
                && let Err(error) = context.verify_directory(&self.working_directory)
            {
                let _ = refuse(error);
                continue;
            }
            if authorizes_work
                && let Some(scope) = &self.launch_account_scope
                && let Err(error) = scope.revalidate()
            {
                let _ = refuse(error);
                continue;
            }
            let loads_earlier = command == Command::LoadEarlier;
            // A side question's refusal is its asker's to show beside the
            // composer, not the conversation's error.
            let side_question = matches!(command, Command::SideQuestion(_));
            let was_selecting_first_model = self.adapter.first_model_pending();
            let prepared = if scoped_interrupt {
                self.adapter.interrupt_interactive_turn()
            } else if let Some(run) = interrupted_run {
                self.adapter.interrupt_run(run)
            } else if reader_interrupt {
                self.adapter.interrupt_by_reader()
            } else if tracked_compaction.is_some() {
                self.adapter.tracked_compaction()
            } else if courier_steer {
                self.adapter.courier_steer(command)
            } else {
                match run {
                    Some(run) => self.adapter.command_for_run(run, command),
                    None => self.adapter.command(command),
                }
            };
            match prepared {
                Ok(step) => {
                    let prompt_request = match &step.prompt_acknowledgement {
                        Some(PromptAcknowledgement::Pending(request)) if interactive_prompt => {
                            Some(request.clone())
                        }
                        _ => None,
                    };
                    if let Some(failure) = login_recovery.as_ref()
                        && let Some(version) = self.adapter.antigravity_login_version()
                    {
                        let result = self
                            .login_probe
                            .as_mut()
                            .ok_or_else(|| {
                                "The running Antigravity account could not be verified".to_owned()
                            })
                            .and_then(|probe| probe.start(failure.clone(), version));
                        if let Err(error) = result {
                            let _ = refuse(error);
                            continue;
                        }
                    }
                    effects.possible();
                    if login_recovery.is_some() {
                        self.login_recovery = login_recovery;
                    }
                    if let Some(request) = tracked_compaction {
                        self.tracked_compaction = Some(request);
                    }
                    let result = self.step(step);
                    // The note says who answered only once the answer went.
                    if result.is_ok()
                        && let Some(note) = review_note.take()
                        && let Err(error) = self.record_note(note)
                    {
                        tracing::warn!(%error, "cannot note who answered a prompt");
                    }
                    // Busy before the caller hears back, so whoever checks
                    // for an idle conversation next sees this turn.
                    let started = starts_turn && result.is_ok();
                    if started {
                        self.apply(Event::Status {
                            busy: true,
                            detail: "Waiting for provider turn".into(),
                        });
                    }
                    if result.is_ok()
                        && !was_selecting_first_model
                        && self.adapter.first_model_pending()
                    {
                        self.first_model_reply = Some(reply);
                    } else if let Some(request) = prompt_request.filter(|_| result.is_ok()) {
                        // A session change can retire the previous request
                        // without certifying its outcome.
                        drop(self.prompt_reply.replace((request, reply)));
                    } else if result.is_ok()
                        && courier_steer
                        && self.adapter.courier_steer_pending()
                    {
                        // Delivered only once the provider says it took it.
                        self.courier_reply = Some(reply);
                        self.publish_activity();
                        if let Some(written) = written.take() {
                            let _ = written.send(());
                        }
                    } else {
                        let _ = reply.send(result.clone().map_err(Rejection::Unacknowledged));
                    }
                    result?;
                    if started {
                        self.publish_activity();
                    }
                }
                Err(message) => {
                    if loads_earlier {
                        // The fill that follows must not ask again for the
                        // page the reader was just refused.
                        self.store
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .history_failed();
                        self.apply(Event::HistoryError(message.clone()));
                    } else if courier_steer {
                        // The courier delivers the messages after the turn
                        // instead; the conversation has nothing to show.
                        tracing::debug!(%message, "the provider refused a courier steer");
                    } else if scheduled_run {
                        tracing::debug!(%message, "the provider refused a scheduled run");
                    } else if !side_question && login_recovery.is_none() {
                        self.apply(Event::Error {
                            message: message.clone(),
                            fatal: false,
                        });
                    }
                    let _ = refuse(message);
                }
            }
        }
        if !closing && !idle_close_granted {
            self.fill_history()?;
        }
        Ok(idle_close_granted)
    }

    fn grant_idle_close(&mut self, request: IdleCloseRequest, closing: bool) -> bool {
        let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let retirement = matches!(request.mode, IdleClose::Retirement { .. });
        let mut codex_parked = None;
        // Only a proved idle actor can return the retryable generation-change
        // receipt. A stale generation must not hide new work or pending I/O.
        // A retirement is opportunistic, so its caller hears a decline as an
        // ungranted close rather than an error.
        let decline = |reason: String| {
            if retirement {
                Ok(false)
            } else {
                Err(Rejection::Refused(reason))
            }
        };
        let readiness = self.update_readiness(&state);
        let result = if closing || self.stop.load(Ordering::Acquire) {
            Err(Rejection::Refused("Chat is closing".into()))
        } else if readiness != UpdateReadiness::Idle {
            decline(idle_close_refusal(readiness, &state))
        } else if retirement
            && (!self.adapter.can_reopen_after_idle_retirement()
                || self
                    .native_holder
                    .as_ref()
                    .is_some_and(|holder| !holder.can_park_codex_on_idle()))
        {
            decline("The provider has no exact idle resume".into())
        } else if (retirement || matches!(request.mode, IdleClose::Capacity(_)))
            && state.background_tasks != 0
        {
            decline("The provider reports background tasks that closing would end".into())
        } else if (retirement || matches!(request.mode, IdleClose::Capacity(_)))
            && state
                .schedule
                .pending(crate::chat::now_ms().unwrap_or_default())
        {
            decline("The provider has scheduled work that closing would cancel".into())
        } else if (retirement || matches!(request.mode, IdleClose::Capacity(_)))
            && !state.queued_messages.is_empty()
        {
            decline("The provider still has queued messages".into())
        } else if (retirement || matches!(request.mode, IdleClose::Capacity(_)))
            && (self.adapter.outcome_pending() || self.adapter.control_pending())
        {
            decline("The provider still owes a response".into())
        } else if let IdleClose::Retirement { expires_at, .. } = request.mode
            // The boot clock is shared with the daemon, whose deadline this is.
            && !crate::process::clock::since_boot().is_ok_and(|now| now < expires_at)
        {
            decline("Idle provider retirement expired".into())
        } else if state.generation == request.generation
            && retirement
            && self.native_holder.is_some()
        {
            codex_parked = self.codex_park_proof(&state, request.mode);
            Ok(codex_parked.is_some())
        } else {
            Ok(state.generation == request.generation)
        };
        let granted = matches!(result, Ok(true));
        let _guard = request
            .acknowledgement
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if Instant::now() >= request.deadline || request.reply.try_send(result).is_err() || !granted
        {
            return false;
        }
        if let Some(detached) = request.mode.detached_work() {
            self.detached_work.decide(detached);
        }
        if matches!(request.mode, IdleClose::AccountSwitch(_))
            && matches!(
                state.native_continuity,
                super::NativeContinuity::Durable { .. }
            )
        {
            self.retain_cleanup_receipt.store(true, Ordering::Release);
        }
        if retirement {
            self.codex_parked_proof = codex_parked;
            self.provider_parked.store(true, Ordering::Release);
        }
        if self.native_installed.load(Ordering::Acquire) {
            self.release_native.store(true, Ordering::Release);
        }
        self.stop.store(true, Ordering::Release);
        true
    }

    fn codex_park_proof(
        &self,
        state: &Snapshot,
        mode: IdleClose,
    ) -> Option<super::native_holder::CodexParkedProof> {
        if mode.detached_work() != Some(DetachedWork::Spare) {
            return None;
        }
        let launch = self.codex_parked_launch.as_ref()?;
        let policy = self.adapter.codex_idle_policy()?;
        let thread = self
            .confirmed_session
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()?;
        Some(launch.park(
            thread,
            state.selected_model.clone(),
            state.reasoning.clone(),
            policy,
        ))
    }
    /// Asks the provider for the earlier page the transcript window has room
    /// for, which no reader asked for; see [`Store::fill`].
    ///
    /// Only while someone has the conversation shown: the host reads windows
    /// of conversations nobody shows, and a page arriving there would change
    /// the generation that its release and retirement checks hold.
    fn fill_history(&mut self) -> Result<(), String> {
        if self.stop.load(Ordering::Acquire)
            || !self.visible.load(Ordering::Acquire)
            || self.queued > QUEUE_BACKPRESSURE
            || self
                .state
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .history_loading
            || !self.store.lock().unwrap_or_else(|p| p.into_inner()).fill()
        {
            return Ok(());
        }
        match self.adapter.command(Command::LoadEarlier) {
            Ok(step) => {
                // A provider may decline without saying so, as one with no
                // history to page yet does.
                let answered = step.events.iter().any(|event| {
                    matches!(
                        event,
                        Event::History { .. }
                            | Event::HistoryLoading(true)
                            | Event::HistoryError(_)
                    )
                });
                self.step(step)?;
                if !answered {
                    self.store
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .history_failed();
                }
                Ok(())
            }
            // Nobody asked for this page, so its failure is nobody's error.
            // The reader can still ask for it, and hear why it failed.
            Err(error) => {
                tracing::debug!(%error, "No earlier history to fill the transcript window");
                self.store
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .history_failed();
                Ok(())
            }
        }
    }
    fn update_readiness(&self, state: &Snapshot) -> UpdateReadiness {
        if !state.ready
            || state.exited
            || !self.pending.is_empty()
            || !self.output.is_empty()
            || self.adapter.compaction_pending()
            || self.adapter.first_model_pending()
        {
            UpdateReadiness::Unready
        } else if state.holds_work() {
            UpdateReadiness::Busy
        } else {
            UpdateReadiness::Idle
        }
    }

    fn observe_update(&self) {
        let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let generation = state.generation;
        let observed = self.observe_next.swap(false, Ordering::AcqRel);
        // Host acknowledgement takes host -> state. Never notify under state.
        drop(state);
        if observed {
            (self.notify)(Update::Observed { generation });
        }
    }
    /// Reads what an exited provider wrote after the read loop ended, up to
    /// its end, and applies its frames. `output_read` once the end is
    /// reached and every frame was applied; a process the provider left
    /// holding the pipe keeps it unread past [`REMAINING_OUTPUT_WAIT`].
    fn read_remaining_output(&mut self) {
        use std::io::Read;
        let Some(mut stdout) = self.stdout_reserve.take() else {
            return;
        };
        let deadline = Instant::now() + REMAINING_OUTPUT_WAIT;
        let mut buffer = [0u8; 64 * 1024];
        let ended = loop {
            match stdout.read(&mut buffer) {
                Ok(0) => break true,
                Ok(read) if self.output.len() + read <= FRAME_LIMIT => {
                    self.output.extend_from_slice(&buffer[..read]);
                }
                Ok(_) => break false,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    if Instant::now() >= deadline {
                        break false;
                    }
                    thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break false,
            }
        };
        let output = std::mem::take(&mut self.output);
        self.scanned = 0;
        let mut lines = output.split(|byte| *byte == b'\n').peekable();
        let mut applied = true;
        while let Some(line) = lines.next() {
            if lines.peek().is_none() {
                // What follows the last newline is an unfinished frame.
                applied &= line.is_empty();
                break;
            }
            if line.is_empty() {
                continue;
            }
            let Ok(frame) = serde_json::from_slice(line) else {
                continue;
            };
            match self.adapter.receive(frame) {
                Ok(step) => {
                    if self.provider_step(step).is_err() {
                        applied = false;
                    }
                }
                Err(_) => {
                    applied = false;
                    break;
                }
            }
        }
        self.output_read = ended && applied;
    }

    fn provider_step(&mut self, mut step: Step) -> Result<(), String> {
        // An account report is not output of this conversation, so it does
        // not mark an offscreen pane as having something new to read.
        let observed = step.events.iter().any(|event| {
            !matches!(
                event,
                Event::AccountUsage(_)
                    | Event::AgentAddress(_)
                    | Event::PromptCache(_)
                    | Event::SideAnswer(_)
            )
        });
        let identity = step.events.iter().rev().find_map(|event| match event {
            Event::Session { id, .. } => Some(Some(id.clone())),
            Event::Reset { .. } => Some(None),
            _ => None,
        });
        #[cfg(target_os = "macos")]
        if let Some(Some(_)) = &identity
            && let Some(peer) = self.native_peer.as_ref()
            && let Some(holder) = self.native_holder.as_mut()
            && self.adapter.server_identity().is_some_and(|server| {
                super::native_holder::verified_codex_version(&server.user_agent).is_none()
            })
            && !self.reconnect_only_reported
            && let Err(error) = holder.observe_update_server(peer)
        {
            tracing::warn!(%error, "native app-server did not provide update release evidence");
        }
        if let Some(Some(thread)) = &identity
            && self.native_holder.is_some()
            && let Some(identity) = self.adapter.server_identity()
            && super::native_holder::verified_codex_version(&identity.user_agent).is_none()
            && !std::mem::replace(&mut self.reconnect_only_reported, true)
        {
            // The holder of an unconfirmed server ends it when the daemon
            // connection is lost, so say which conversation that leaves
            // without the continuity the holder otherwise provides.
            tracing::warn!(
                %thread,
                version = super::native_holder::codex_version(&identity.user_agent)
                    .unwrap_or("unrecognized"),
                user_agent = %identity.user_agent,
                verified = ?super::native_holder::VERIFIED_CODEX_VERSIONS,
                "Codex version is not verified for durable continuity; this conversation's \
                 server ends if the daemon exits or restarts, and the conversation then \
                 resumes from disk without its running turn"
            );
        }
        if let Some(Some(thread)) = &identity
            && let Some(holder) = &mut self.native_holder
            && let Some(identity) = self.adapter.server_identity()
            && let Some(version) =
                super::native_holder::verified_codex_version(&identity.user_agent)
        {
            let process = self
                .native_peer
                .clone()
                .ok_or("Missing verified app-server peer")?;
            holder.confirm(thread.clone(), identity.clone(), process)?;
            // Durable continuity is a claim about this thread. Name it first,
            // so nobody can observe the claim without its conversation.
            *self
                .confirmed_session
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = Some(thread.clone());
            self.state
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .native_continuity = super::NativeContinuity::Durable {
                provider_version: version.to_owned(),
            };
            self.dirty = true;
        }
        if self.adapter.queued_turn_pending() {
            // Save the complete predecessor evidence before attempting its
            // control writes or preparing the next prompt. The busy
            // projection and exact queued input stay in place here.
            let writes = std::mem::take(&mut step.writes);
            self.apply_step(step, identity)?;
            self.stage_writes(writes)?;
            self.stage_queued_turn()?;
        } else {
            self.apply_step(step, identity)?;
        }
        if observed {
            self.observe_update();
        }
        Ok(())
    }
    fn step(&mut self, step: Step) -> Result<(), String> {
        self.apply_step(step, None)
    }
    fn settle_compaction(&mut self, mut outcome: crate::agent_execution::CompactionOutcome) {
        use crate::agent_execution::CompactionOutcome::{Completed, Failed, Unconfirmed};
        if let Some(request) = self.tracked_compaction.take() {
            const MAX_REASON_BYTES: usize = 2048;
            match &mut outcome {
                Failed(reason) | Unconfirmed(reason) => {
                    reason.truncate(reason.floor_char_boundary(MAX_REASON_BYTES));
                }
                Completed => {}
            }
            let mut receipts = self
                .compaction_receipts
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if receipts.outcomes.len() == 32 {
                receipts.outcomes.pop_front();
            }
            receipts.outcomes.push_back((request, outcome));
        }
    }

    fn stage_queued_turn(&mut self) -> Result<(), String> {
        if let Some(scope) = &self.launch_account_scope
            && !self.stop.load(Ordering::Acquire)
        {
            scope.revalidate()?;
        }
        // Admission follows the predecessor's settlement. A close that
        // wins here leaves the queue held. An admitted turn continues
        // through normal writes and interruption, including partial frames.
        if self.stop.load(Ordering::Acquire) {
            self.adapter.defer_queued_turn();
            self.apply(Event::Status {
                busy: false,
                detail: "Ready".into(),
            });
            self.publish_activity();
            return Ok(());
        }
        let step = self.adapter.prepare_queued_turn()?;
        self.project_queued_turn(step)
    }

    fn project_queued_turn(&mut self, step: Step) -> Result<(), String> {
        let Step {
            writes,
            events,
            notification_preview: None,
            released_reservation: None,
            history_append: None,
            compaction: None,
            suppress_current_notification: false,
            detached_turn_content: None,
            execution_without_usage: None,
            execution_capture: None,
            prompt_acknowledgement: None,
        } = step
        else {
            return Err("Unexpected provider effects in an ACP queued turn".into());
        };
        let mut prompts = writes
            .iter()
            .enumerate()
            .filter(|(_, frame)| frame["method"] == "session/prompt");
        let Some((prompt, frame)) = prompts.next() else {
            return Err("Missing prompt write for the ACP queued turn".into());
        };
        let request = frame["id"]
            .as_u64()
            .ok_or("Missing prompt request ID for the ACP queued turn")?;
        if prompts.next().is_some() {
            return Err("Multiple prompt writes for the ACP queued turn".into());
        }
        let pending_len = self.pending.len();
        let queued = self.queued;
        let write_started = self.write_started;
        let applied = self
            .stage_writes(writes)
            .and_then(|()| self.publish_queued_turn(events));
        let item_ids = match applied {
            Ok(item_ids) => item_ids,
            Err(error) => {
                // The actor has not reached the transport. Drop the entire
                // successor suffix and retain its exact input for recovery.
                self.pending.truncate(pending_len);
                self.queued = queued;
                self.write_started = write_started;
                return Err(error);
            }
        };
        // The prompt can be between older control writes and optional title
        // requests. Only its final byte discharges the recovery receipt.
        let write = &mut self.pending[pending_len + prompt];
        debug_assert!(!write.expendable);
        write.queued_turn = Some(QueuedPromptWrite { request, item_ids });
        Ok(())
    }

    fn publish_queued_turn(&mut self, mut events: Vec<Event>) -> Result<Vec<String>, String> {
        self.recognize_live_items(&mut events);
        let store = self.store.clone();
        let state = self.state.clone();
        let mut preview = state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .notification_preview
            .as_ref()
            .clone();
        let (name_changed, error_changed, item_ids) = {
            let mut store = store.lock().unwrap_or_else(|p| p.into_inner());
            let (queue, events, item_ids) = store.apply_queued_turn(events, |event| {
                super::notification::observe(&mut preview, event, &self.receipt_retries.pending);
            })?;
            // Readers acquire Store before state. Publish the queue and the
            // successor's turn boundary with the committed transcript.
            let mut state = state.lock().unwrap_or_else(|p| p.into_inner());
            state.queued_messages = queue;
            state.notification_preview = Arc::new(preview);
            let mut name_changed = false;
            for event in events {
                if matches!(event, Event::TurnStarted) {
                    self.attention.start();
                }
                name_changed |= self.project_resident_event(&mut state, event, true);
            }
            self.resident_dirty |= self.retained_observer.is_some();
            (name_changed, self.account_projection(&mut state), item_ids)
        };
        self.notify_projection(name_changed, error_changed);
        self.publish_activity();
        Ok(item_ids)
    }

    fn recover_exited_queue(&mut self, recovery: &Mutex<Option<Arc<[super::QueuedMessage]>>>) {
        let queue = self.adapter.recovery_queue().map(Arc::from);
        let ids: Vec<_> = self
            .pending
            .iter_mut()
            .filter_map(|write| write.queued_turn.take())
            .flat_map(|prompt| prompt.item_ids)
            .collect();
        let mut store = self.store.lock().unwrap_or_else(|p| p.into_inner());
        // Publish the recovery receipt under the same Store lock used by
        // snapshot readers. Completed frames have already been popped from
        // the write queue, leaving only the row IDs of incomplete frames.
        let removal = if ids.is_empty() {
            Ok(())
        } else {
            store.apply(Event::ItemsRemoved { ids }).map(|_| ())
        };
        *recovery.lock().unwrap_or_else(|p| p.into_inner()) = queue;
        drop(store);
        if let Err(error) = removal {
            tracing::warn!(%error, "undelivered queued rows could not be removed");
            let warning =
                "The transcript may still show queued messages that did not reach the agent.";
            let message = self
                .state
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .error
                .as_ref()
                .map_or_else(
                    || warning.to_owned(),
                    |cause| format!("{warning}\n\n{cause}"),
                );
            self.apply(Event::Error {
                message,
                fatal: false,
            });
        }
    }

    fn stage_writes(&mut self, writes: Vec<serde_json::Value>) -> Result<(), String> {
        // Provider startup and queued turns can issue these requests after
        // the command that led to them has returned. Recheck at the wire
        // boundary while leaving interrupts and cleanup usable.
        if let Some(context) = &self.launch_context
            && writes.iter().any(|frame| {
                matches!(
                    frame["method"].as_str(),
                    Some(
                        "thread/start"
                            | "thread/resume"
                            | "session/new"
                            | "session/load"
                            | "turn/start"
                            | "session/prompt"
                    )
                )
            })
        {
            context.verify_directory(&self.working_directory)?;
        }
        for value in writes {
            let expendable = self.adapter.expendable_write(&value);
            let mut frame = BoundedFrame(Vec::new());
            serde_json::to_writer(&mut frame, &value)
                .map_err(|error| format!("Provider JSON request: {error}"))?;
            let mut bytes = frame.0;
            if self.child.is_some() {
                reserve_frame(&mut bytes, 1)?;
                bytes.push(b'\n');
            }
            if self.queued + bytes.len() > QUEUE_LIMIT {
                return Err("Provider stdin queue exceeds 64 MiB; no frames discarded".into());
            }
            self.queued += bytes.len();
            self.pending.push_back(QueuedWrite {
                bytes,
                expendable,
                queued_turn: None,
            });
            if self.write_started.is_none() {
                self.write_started = Some(Instant::now());
            }
        }
        Ok(())
    }

    fn recognize_live_items(&mut self, events: &mut [Event]) {
        let items = events.iter_mut().filter_map(|event| match event {
            Event::Item(item) if item.role == super::Role::User => Some(item),
            _ => None,
        });
        let lookup = recognize_prompts(self.messages.as_deref(), items);
        self.receipt_retries.observe_lookup(lookup, Instant::now());
    }

    fn settle_execution(
        &mut self,
        run: crate::model::RunId,
        without_usage: Option<crate::model::RunId>,
    ) -> Result<(), String> {
        let usage = if without_usage == Some(run) {
            Default::default()
        } else {
            self.state
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .usage
                .clone()
        };
        self.execution.settle(run, usage)
    }

    /// Applies one frame. `confirmed` is the conversation identity the
    /// provider left the frame with, when the frame changed it.
    fn apply_step(
        &mut self,
        mut step: Step,
        confirmed: Option<Option<String>>,
    ) -> Result<(), String> {
        // Everything that names a turn by what began it, from the live
        // preview to the notifications this frame sends, reads it as the
        // transcript shows it: a prompt cagents or another agent sent is
        // theirs, never the person's words.
        self.recognize_live_items(&mut step.events);
        if let Some(outcome) = step.compaction {
            self.settle_compaction(outcome);
        }
        let suppress_current_notification = step.suppress_current_notification;
        if !suppress_current_notification && let Some(mut preview) = step.notification_preview {
            let mut pending = None;
            preview.open_frames(|item| {
                if crate::chat::recognize_internal_prompt(item) || self.messages.is_none() {
                    return;
                }
                // Codex can transfer a preview from a frame already committed
                // to the transcript. Use its classification, including a
                // completed retry, without reading the receipt database again.
                let live = step.events.iter().find_map(|event| match event {
                    Event::Item(live) if live.id == item.id && live.role == item.role => Some(live),
                    _ => None,
                });
                let delivery = match live.map(|live| &live.content) {
                    Some(ItemContent::Delivery {
                        kind,
                        from,
                        sender,
                        summary,
                        ..
                    }) => Some(ItemContent::Delivery {
                        kind: *kind,
                        from: from.clone(),
                        sender: sender.clone(),
                        summary: summary.clone(),
                        body: String::new(),
                    }),
                    Some(_) => None,
                    None => self
                        .store
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .recognized_receipt_content(&item.id),
                };
                if let Some(delivery) = delivery {
                    item.content = delivery;
                } else if self.receipt_retries.pending.contains(&item.id)
                    && crate::agent_execution::mailbox::may_need_receipt(item)
                {
                    pending = Some(item.clone());
                }
            });
            if let Some(item) = pending {
                preview.defer_receipt(&item);
            }
            self.state
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .notification_preview = Arc::new(preview);
        }
        self.stage_writes(step.writes)?;
        use super::protocol::ExecutionCapture;
        let provisional = matches!(step.execution_capture, Some(ExecutionCapture::Provisional));
        match step.execution_capture {
            Some(ExecutionCapture::Confirm(run)) => self.execution.set_provisional(run, false)?,
            Some(ExecutionCapture::Discard { run, diagnostic }) => {
                self.execution.discard_capture(run, diagnostic)?;
            }
            Some(ExecutionCapture::Provisional) | None => {}
        }
        let execution_scope = step.events.iter().find_map(|event| match event {
            Event::Execution {
                run,
                event: crate::agent_execution::ProviderEvent::Scope,
            } => Some(*run),
            _ => None,
        });
        let mut execution_events = Vec::new();
        let mut interrupted_executions = HashSet::new();
        let mut addresses = Vec::new();
        let mut frame_contents = if !suppress_current_notification
            && step
                .events
                .iter()
                .any(|event| matches!(event, Event::TurnFinished { .. }))
        {
            let frame_context = {
                let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
                super::notification::FrameContext::capture(&state)
            };
            frame_context.project(&step.events, &self.receipt_retries.pending)
        } else {
            Default::default()
        };
        // Preserve decoded outcomes even when the transcript cache fails.
        // Stop further Store writes, then report the original error after
        // this bounded frame's semantic proof has been published.
        let mut frame_error = None;
        if let Some(mut append) = step.history_append {
            let lookup = recognize_prompts(self.messages.as_deref(), append.items.iter_mut());
            self.receipt_retries.observe_lookup(lookup, Instant::now());
            let result = self
                .store
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .append_history(append);
            match result {
                Ok(warnings) => {
                    self.touch();
                    step.events
                        .extend(warnings.into_iter().map(|message| Event::Error {
                            message,
                            fatal: false,
                        }));
                }
                Err(error) => frame_error = Some(error),
            }
        }
        for mut event in step.events {
            if suppress_current_notification
                && let Event::TurnFinished {
                    key: Some(key),
                    outcome,
                } = &event
                && let Some(content) = step.detached_turn_content.take()
            {
                (self.notify)(Update::AttentionContext {
                    evidence: crate::notifications::Evidence {
                        key: key.clone(),
                        kind: *outcome,
                    },
                    content: Some(content),
                });
                continue;
            }
            if matches!(event, Event::TurnStartConfirmed) {
                if !suppress_current_notification {
                    self.resident_dirty = true;
                    let generation = self
                        .state
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .turn_generation;
                    (self.notify)(Update::TurnStarted { generation });
                }
                continue;
            }
            if let Event::Execution { run, event } = event {
                use crate::{agent_execution::ProviderEvent, notifications::Kind};
                match event {
                    ProviderEvent::Started { key } => {
                        let update = self.execution.start(run, key)?;
                        if provisional {
                            self.execution.set_provisional(run, true)?;
                        }
                        (self.notify)(Update::Execution { run, update });
                    }
                    ProviderEvent::Finished {
                        outcome: Kind::Interrupted,
                    } => {
                        // Capture the old conversation's usage before a
                        // following Reset or Session can replace it.
                        self.settle_execution(run, step.execution_without_usage)?;
                        let update = self.execution.finish(run, Kind::Interrupted)?;
                        interrupted_executions.insert(run);
                        (self.notify)(Update::Execution { run, update });
                    }
                    event => execution_events.push((run, event)),
                }
                continue;
            }
            // An answer beside the conversation is not part of it: the
            // surfaces get it, and the store, snapshot and any automation run
            // never do.
            if let Event::SideAnswer(answer) = event {
                (self.notify)(Update::SideAnswer(answer));
                continue;
            }
            if let Some(run) = execution_scope {
                self.execution.observe(run, &event);
            }
            if let Event::AccountUsage(report) = event {
                (self.notify)(Update::AccountUsage {
                    report,
                    observed_at: observed_at().unwrap_or_default(),
                });
                continue;
            }
            if let Event::ActiveModel(model) = event {
                self.prompt_cache
                    .model(model.as_ref().map(|model| model.id.as_str()));
                let changed = {
                    let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
                    if state.active_model != model {
                        state.active_model = model.clone();
                        state.active_model_revision = state.active_model_revision.saturating_add(1);
                        Some(state.active_model_revision)
                    } else {
                        None
                    }
                };
                if let Some(revision) = changed {
                    (self.notify)(Update::ActiveModel { revision, model });
                }
                continue;
            }
            if let Event::PromptCache(evidence) = event {
                // A frame of an earlier turn says nothing about the cache now.
                if !suppress_current_notification && self.prompt_cache.observe(evidence) {
                    self.resident_dirty = true;
                }
                continue;
            }
            if let Event::AgentAddress(address) = event {
                addresses.push(address);
                continue;
            }
            let fatal = match &event {
                Event::Error {
                    message,
                    fatal: true,
                } => Some(message.clone()),
                _ => None,
            };
            // The disk-backed transcript store consumes text/tool items. Keep
            // their bounded live excerpt before that boundary, without ever
            // hydrating the page a window happens to be reading.
            if !suppress_current_notification
                && matches!(
                    &event,
                    Event::Item(_)
                        | Event::TextDelta { .. }
                        | Event::TurnStarted
                        | Event::Reset { .. }
                )
            {
                let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
                super::notification::observe(
                    Arc::make_mut(&mut state.notification_preview),
                    &event,
                    &self.receipt_retries.pending,
                );
            }
            // Only clone semantic metadata, never transcript/tool bodies.
            let authority = matches!(
                &event,
                Event::TurnStarted
                    | Event::TurnAdopted
                    | Event::TurnSettled
                    | Event::TurnFinished { .. }
                    | Event::Usage(_)
                    | Event::ContextBudgetInvalidated
                    | Event::Session { .. }
            )
            .then(|| event.clone());
            let events = if frame_error.is_some() {
                None
            } else {
                if matches!(event, Event::History { .. } | Event::LatestHistory { .. }) {
                    let lookup = recognize_event(self.messages.as_deref(), &mut event);
                    self.receipt_retries.observe_lookup(lookup, Instant::now());
                }
                match self
                    .store
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .apply(event)
                {
                    Ok(events) => Some(events),
                    Err(error) => {
                        frame_error = Some(error);
                        None
                    }
                }
            };
            if let Some(events) = events {
                if events.is_empty() || suppress_current_notification {
                    self.touch();
                }
                for event in events {
                    // Preserve history and independently identified children
                    // and requests. Old parent-turn scalar metadata cannot
                    // replace the current turn's state or notification input.
                    if suppress_current_notification
                        && matches!(
                            &event,
                            Event::Error { .. }
                                | Event::Usage(_)
                                | Event::ContextBudgetInvalidated
                                | Event::Plan { .. }
                                | Event::Status { .. }
                                | Event::Waiting(_)
                                | Event::TurnStarted
                                | Event::TurnAdopted
                                | Event::TurnSettled
                                | Event::TurnFinished { .. }
                        )
                    {
                        continue;
                    }
                    let content = matches!(&event, Event::TurnFinished { .. })
                        .then(|| frame_contents.pop_front())
                        .flatten();
                    self.apply_with_attention(event, content, true);
                }
            } else if let Some(event) = authority {
                if suppress_current_notification {
                    continue;
                }
                let content = matches!(&event, Event::TurnFinished { .. })
                    .then(|| frame_contents.pop_front())
                    .flatten();
                self.apply_with_attention(event, content, true);
            }
            if self.retained > STATE_LIMIT {
                frame_error.get_or_insert_with(|| {
                    "Provider request/model metadata exceeds native IPC presentation capacity"
                        .into()
                });
            }
            if let Some(message) = fatal {
                frame_error.get_or_insert(message);
            }
        }
        if let Some(detail) = step.released_reservation {
            self.apply(Event::Waiting(false));
            self.apply(Event::Status {
                busy: false,
                detail,
            });
        }
        if !addresses.is_empty() && self.agent_addresses.learn(addresses) {
            (self.notify)(Update::AgentAddresses(self.agent_addresses.list()));
        }
        // An outcome is acted on as soon as it is published, and its reader
        // asks which conversation produced it. Answer before announcing.
        if let Some(confirmed) = confirmed {
            *self
                .confirmed_session
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = confirmed;
        }
        // The provider's final usage/items may follow its settlement in this
        // same frame. Freeze only after applying the whole frame, then publish
        // its final outcome (which may arrive in a much later frame).
        for (run, event) in execution_events {
            match event {
                crate::agent_execution::ProviderEvent::Settled => {
                    // An inline interruption already froze and published this run.
                    if !interrupted_executions.contains(&run) {
                        self.settle_execution(run, step.execution_without_usage)?;
                    }
                }
                crate::agent_execution::ProviderEvent::Finished { outcome } => {
                    let update = self.execution.finish(run, outcome)?;
                    (self.notify)(Update::Execution { run, update });
                }
                crate::agent_execution::ProviderEvent::Started { .. } => unreachable!(),
                crate::agent_execution::ProviderEvent::Scope => {}
            }
        }
        let courier_answer = self.courier_steer_answer();
        self.publish_activity();
        // After publishing, so a courier that hears back sees whether the
        // conversation now takes its next message.
        if let Some((reply, outcome)) = courier_answer {
            let _ = reply.send(outcome);
        }
        if let Some(PromptAcknowledgement::Settled { request, result }) =
            step.prompt_acknowledgement
            && let Some((_, reply)) = self
                .prompt_reply
                .take_if(|(pending, _)| *pending == request)
        {
            let _ = reply.send(result.map_err(Rejection::Refused));
        }
        if self.first_model_reply.is_some()
            && !self.adapter.first_model_pending()
            && let Some(reply) = self.first_model_reply.take()
        {
            let _ = reply.send(
                frame_error
                    .clone()
                    .map_or(Ok(()), |error| Err(Rejection::Unacknowledged(error))),
            );
        }
        match frame_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
    fn publish_current_attention(&self, evidence: crate::notifications::Evidence) {
        let content = {
            let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            super::notification::notification_content(&state, evidence.kind)
        };
        (self.notify)(Update::AttentionContext {
            evidence,
            content: Some(content),
        });
    }
    fn apply(&mut self, event: Event) {
        self.apply_with_attention(event, None, false);
    }
    /// Adds an item the daemon wrote itself, such as who answered a prompt,
    /// to the transcript: kept in the store, as the provider's items are, so
    /// it outlives the resident window.
    fn record_note(&mut self, item: super::Item) -> Result<(), String> {
        let events = self
            .store
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .apply(Event::Item(item))?;
        for event in events {
            self.apply_with_attention(event, None, true);
        }
        Ok(())
    }
    fn apply_with_attention(
        &mut self,
        event: Event,
        content: Option<crate::notifications::Content>,
        preview_observed: bool,
    ) {
        if matches!(&event, Event::Session { .. })
            && let Some(policy) = self.adapter.codex_idle_policy()
        {
            self.provider_policy
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .codex_idle = Some(policy);
        }
        // The Store consumes parent bodies. Child bodies still project here,
        // and Claude repeats the same identity on ordinary body frames.
        // Neither should turn hidden streaming into metadata RPCs.
        if self.retained_observer.is_some() {
            self.resident_dirty |= match &event {
                Event::Item(_)
                | Event::TextDelta { .. }
                | Event::OutputDelta { .. }
                | Event::SubagentItem { .. }
                | Event::SubagentTextDelta { .. }
                | Event::SubagentOutputDelta { .. }
                | Event::ToolSettlement { .. } => false,
                Event::Session { id, title } => {
                    let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
                    let changed = state.session_id.as_deref() != Some(id.as_str())
                        || title
                            .as_ref()
                            .is_some_and(|title| state.title.as_ref() != Some(title));
                    drop(state);
                    changed
                        || self
                            .confirmed_session
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .as_deref()
                            != Some(id.as_str())
                }
                _ => true,
            };
        }
        let reset = matches!(event, Event::Reset { .. });
        let child_changed = matches!(
            &event,
            Event::Subagent { .. }
                | Event::SubagentRetired { .. }
                | Event::SubagentItem { .. }
                | Event::SubagentTextDelta { .. }
                | Event::SubagentOutputDelta { .. }
                | Event::SubagentItemsRemoved { .. }
                | Event::SubagentMerged { .. }
                | Event::ToolSettlement {
                    parent: Some(_),
                    ..
                }
                | Event::Reset { .. }
        );
        if matches!(
            event,
            Event::TurnStarted
                | Event::TurnAdopted
                | Event::TurnSettled
                | Event::TurnFinished { .. }
        ) {
            let starting = matches!(event, Event::TurnStarted | Event::TurnAdopted);
            if !starting {
                let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
                state.parent_turn_active = false;
                if let Event::TurnFinished { outcome, .. } = &event
                    && record_turn_outcome(&mut state, *outcome)
                {
                    // An outcome after the conversation came to rest changes
                    // what it says without any other event to publish it.
                    state.generation = state.generation.saturating_add(1);
                    self.resident_dirty = true;
                    self.dirty = true;
                }
            }
            if let Some(evidence) = self.attention.apply(&event) {
                (self.notify)(Update::AttentionContext { evidence, content });
            }
            if !starting {
                return;
            }
        }
        if reset {
            self.attention.apply(&event);
            *self
                .confirmed_session
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = None;
        }
        let diagnostic_store = child_changed.then(|| self.store.clone());
        let mut diagnostic_store = diagnostic_store
            .as_ref()
            .map(|store| store.lock().unwrap_or_else(|p| p.into_inner()));
        let shared_state = self.state.clone();
        let mut state = shared_state.lock().unwrap_or_else(|p| p.into_inner());
        let name_changed = self.project_resident_event(&mut state, event, preview_observed);
        if let Some(store) = &mut diagnostic_store {
            if reset {
                // The Store resets before resident state. Invalidate again
                // after projecting this event so hydration between those
                // steps cannot retain pre-reset child rows.
                store.invalidate_presentations();
            }
            let owners = store.diagnostics.owners(&state);
            drop(state);
            // Keep the store lock across projection and source publication so
            // no snapshot caches this generation without its final authority.
            // Disk pruning itself never holds the resident-state lock.
            store.diagnostics.retain(&owners);
            state = shared_state.lock().unwrap_or_else(|p| p.into_inner());
            store.diagnostics.publish(&mut state);
        }
        let error_changed = self.account_projection(&mut state);
        drop(state);
        drop(diagnostic_store);
        self.notify_projection(name_changed, error_changed);
    }

    fn project_resident_event(
        &mut self,
        state: &mut Snapshot,
        event: Event,
        preview_observed: bool,
    ) -> bool {
        recover_login_error(&mut state.error, &mut self.login_recovery, &event);
        if self.login_recovery.is_none()
            && let Some(probe) = self.login_probe.as_mut()
        {
            probe.cancel();
        }
        recover_history_error(&mut state.error, &mut self.history_error, &event);
        let name_changed = match &event {
            Event::OpeningTitle(title) => state.opening_title.as_ref() != Some(title),
            Event::ProviderTitleCleared { id } => {
                state.session_id.as_ref() == Some(id) && !state.provider_title_cleared
            }
            Event::Session { id, title } => {
                state.session_id.as_ref() != Some(id)
                    || title
                        .as_ref()
                        .is_some_and(|title| state.title.as_ref() != Some(title))
            }
            Event::Reset { .. } => state.session_id.is_some() || state.opening_title.is_some(),
            _ => false,
        };
        // How the provider reads the request, kept while it waits, so a
        // one-tap answer is chosen by what it gives, not by its ID, for a
        // request the provider says its line shows whole.
        if let Event::Request(request) = &event {
            let answers = request
                .actions
                .iter()
                .filter_map(|action| {
                    self.adapter
                        .plain_answer(request, &action.id)
                        .map(|reading| (action.id.clone(), reading))
                })
                .collect();
            let reading = crate::chat::RequestReading {
                line: self.adapter.approval_line(request),
                answers,
            };
            state.request_readings.insert(request.id.clone(), reading);
        }
        apply_projected_event(
            state,
            &mut self.indices,
            &mut self.retired,
            event,
            preview_observed,
        );
        if !state.request_readings.is_empty() {
            let requests = &state.requests;
            state
                .request_readings
                .retain(|id, _| requests.iter().any(|request| &request.id == id));
        }
        name_changed
    }

    fn account_projection(&mut self, state: &mut Snapshot) -> bool {
        // Only metadata is resident independently of the disk-backed window.
        let items = std::mem::take(&mut state.items);
        let child_items: Vec<_> = state
            .subagents
            .iter_mut()
            .map(|agent| std::mem::take(&mut agent.items))
            .collect();
        // Owned edit summaries have their own item/byte budgets; they do not
        // count toward the provider's request/model identity budget.
        let file_changes = std::mem::take(&mut state.file_changes);
        let mut counter = ByteCounter(0);
        let _ = serde_json::to_writer(&mut counter, state);
        state.file_changes = file_changes;
        state.items = items;
        for (agent, items) in state.subagents.iter_mut().zip(child_items) {
            agent.items = items;
        }
        let error_changed = self.published_error != state.error;
        if error_changed {
            self.published_error.clone_from(&state.error);
        }
        self.retained = counter.0;
        state.generation = state.generation.saturating_add(1);
        self.dirty = true;
        error_changed
    }

    fn notify_projection(&self, name_changed: bool, error_changed: bool) {
        if name_changed {
            (self.notify)(Update::ConversationNameChanged);
        }
        if error_changed {
            (self.notify)(Update::FailureChanged);
        }
    }
    /// The provider's answer to the courier's steer, once it has one, with
    /// the courier waiting for it.
    fn courier_steer_answer(&mut self) -> Option<(CommandReply, Result<(), Rejection>)> {
        let outcome = self.adapter.take_courier_steer()?;
        let Some(reply) = self.courier_reply.take() else {
            // The courier stopped waiting, so it counts the message delivered.
            if let Err(error) = outcome {
                tracing::warn!(
                    ?error,
                    "the provider refused a courier steer after the courier stopped waiting"
                );
            }
            return None;
        };
        Some((reply, outcome))
    }
    /// Whether the courier may steer messages into the running turn: the
    /// snapshot allows it, the provider takes them into this turn, the turn
    /// answers no correlated run, whose reply they would change, it is
    /// neither compacting nor being stopped, and no earlier steer awaits the
    /// provider's answer. What the courier is told and what the actor admits
    /// are this one judgement.
    fn courier_may_steer(&self, state: &Snapshot) -> bool {
        accepts_courier_steer(state)
            && !self.adapter.compaction_pending()
            && !self.stop.load(Ordering::Acquire)
            && self.adapter.courier_steers()
            && self.execution.active().is_none()
            && self.courier_reply.is_none()
    }

    fn publish_activity(&mut self) {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        // Evaluate after the whole provider frame, including any children or
        // attention requests reported after the parent result.
        if self.attention.finish(&mut state, observed_at()) {
            self.resident_dirty = true;
            state.generation = state.generation.saturating_add(1);
            self.dirty = true;
        }
        // The adapter's own account of a compaction, read after the whole
        // frame or command, so the snapshot drops it however it ended. A
        // provider that has exited compacts nothing.
        let compacting = !state.exited && self.adapter.compacting();
        if state.compacting != compacting {
            state.compacting = compacting;
            state.generation = state.generation.saturating_add(1);
            self.dirty = true;
        }
        let activity = state.activity();
        let unknown = (activity == ActivityState::Idle
            && state.turn_outcome == Some(crate::notifications::Kind::Interrupted))
        .then_some(
            state
                .finished_at
                .map(|finished_at| super::UnknownTurnOutcome {
                    finished_at,
                    stopped_by_reader: state.unknown_turn_stopped_by_reader,
                }),
        )
        .flatten();
        let generation = state.generation;
        let waiting_fingerprint = if activity.waits_on_user() {
            super::notification::waiting_fingerprint(&state.requests)
        } else {
            None
        };
        let waiting_changed = waiting_fingerprint != self.waiting_fingerprint;
        self.waiting_fingerprint = waiting_fingerprint;
        let became_ready = state.ready && !self.ready;
        self.ready = state.ready;
        let compacting = self.adapter.compaction_pending();
        self.compaction_pending.store(compacting, Ordering::Release);
        let prompt_available = !compacting
            && !self.adapter.first_model_pending()
            && accepts_prompt(&state)
            && !self.stop.load(Ordering::Acquire);
        let became_available = prompt_available && !self.prompt_available;
        self.prompt_available = prompt_available;
        // The person's queue can empty while the conversation stays idle,
        // which changes neither activity nor prompt availability.
        let courier_available = prompt_available && state.queued_messages.is_empty();
        let courier_released = courier_available && !self.courier_available;
        self.courier_available = courier_available;
        // A running turn can come to take messages with no change of
        // activity: what the person queued is taken, a question is
        // answered, or a correlated run's reply is sent.
        let courier_steers = self.courier_may_steer(&state);
        self.courier_steerable
            .store(courier_steers, Ordering::Release);
        let steer_released = courier_steers && !self.courier_steers;
        self.courier_steers = courier_steers;
        let schedule = (state.schedule != self.published_schedule).then(|| {
            self.published_schedule = state.schedule.clone();
            state.schedule.outline()
        });
        drop(state);
        self.adapter.maintain_turn_outcome(unknown);
        let baselined = std::mem::replace(&mut self.attention_baselined, true);
        let activity_changed = activity != self.activity;
        if activity_changed {
            self.activity = activity;
            if let Some((run, update)) = self.execution.activity(activity) {
                (self.notify)(Update::Execution { run, update });
            }
        }
        if activity.waits_on_user() && baselined && (activity_changed || waiting_changed) {
            self.publish_current_attention(crate::notifications::Evidence {
                key: format!("{}:waiting:{generation}", self.attention.key),
                kind: crate::notifications::Kind::Waiting,
            });
        }
        if activity_changed {
            (self.notify)(Update::Activity {
                state: activity,
                generation,
            });
        }
        if let Some(schedule) = schedule {
            (self.notify)(Update::Schedule {
                generation,
                schedule,
            });
        }
        if became_ready {
            (self.notify)(Update::Ready);
        }
        if became_available {
            // `provider_step` follows removal of its complete JSON line from
            // `output`, so an accepting provider has no framing bytes whose
            // ownership we could discard here. A large tool result otherwise
            // leaves its geometric allocation resident for the lifetime of a
            // retained actor, one process per Claude conversation.
            self.reclaim_idle_frame_buffer();
        }
        if became_available || courier_released || steer_released {
            (self.notify)(Update::PromptAvailable);
        }
        if let Some(previous) = &mut self.followed_generation
            && std::mem::replace(previous, generation) != generation
            && let Some(observer) = &self.record_observer
            && observer.swap(false, Ordering::AcqRel)
        {
            (self.notify)(Update::RecordChanged);
        }
        // apply_step has installed confirmed_session before reaching here.
        self.publish_resident_metadata();
    }
    fn publish_resident_metadata(&mut self) {
        if std::mem::take(&mut self.resident_dirty)
            && let Some(observer) = &self.retained_observer
        {
            (observer.changed)();
        }
    }
    fn touch(&mut self) {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .generation += 1;
        self.dirty = true;
    }

    fn reclaim_idle_frame_buffer(&mut self) {
        if release_idle_frame_buffer(&mut self.output) {
            // Do not call process-wide malloc_trim here: ordinary ACP/OMP
            // actors share cagentsd's allocator and would serialize its
            // unrelated arenas.
            #[cfg(any(test, feature = "test-support"))]
            self.idle_frame_buffer_capacity
                .store(self.output.capacity(), Ordering::Release);
        }
    }
}

/// Return idle JSON-line framing slack to the allocator. Callers must retain
/// any incomplete frame; a complete frame has already been parsed and moved to
/// its durable transcript/state owners before this boundary.
fn release_idle_frame_buffer(buffer: &mut Vec<u8>) -> bool {
    if !buffer.is_empty() || buffer.capacity() <= IDLE_FRAME_BUFFER_CAPACITY {
        return false;
    }
    buffer.shrink_to(IDLE_FRAME_BUFFER_CAPACITY);
    true
}

fn page_command(store: &Mutex<Store>, command: &Command) -> Result<store::PageResult, String> {
    let mut store = store.lock().unwrap_or_else(|p| p.into_inner());
    match command {
        Command::LoadEarlier => store.earlier(),
        Command::LoadLater => store.later(),
        Command::Seek { index } => store.seek(*index),
        Command::Refresh => {
            store.latest();
            Ok(store::PageResult::AskProvider)
        }
        _ => Ok(store::PageResult::AskProvider),
    }
}
fn reserve_frame(bytes: &mut Vec<u8>, additional: usize) -> Result<(), String> {
    let required = bytes
        .len()
        .checked_add(additional)
        .ok_or("Provider frame length overflow")?;
    if required > FRAME_LIMIT + 1 {
        return Err("Provider frame exceeds 32 MiB".into());
    }
    if required > bytes.capacity() {
        let capacity = required.next_power_of_two().min(FRAME_LIMIT + 1);
        bytes
            .try_reserve_exact(capacity - bytes.len())
            .map_err(|error| error.to_string())?;
    }
    Ok(())
}
struct BoundedFrame(Vec<u8>);
impl Write for BoundedFrame {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if bytes.len() > FRAME_LIMIT.saturating_sub(self.0.len()) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "Provider request exceeds 32 MiB",
            ));
        }
        reserve_frame(&mut self.0, bytes.len()).map_err(std::io::Error::other)?;
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
struct ByteCounter(usize);
impl Write for ByteCounter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0 = self.0.saturating_add(bytes.len());
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
/// Unix milliseconds for the moment the daemon observed an item change, read
/// from the same clock the surface measures an elapsed time against.
pub(super) fn observed_at() -> Option<u64> {
    crate::chat::now_ms()
}
fn recover_login_error(error: &mut Option<String>, pending: &mut Option<String>, event: &Event) {
    match event {
        Event::LoginVerificationFailed { failure, detail } => {
            if pending.as_ref() == Some(failure) && error.as_ref() == Some(failure) {
                // Antigravity keeps the original sign-in advice on an
                // inconclusive check. Codex can describe its specific mismatch.
                if !detail.is_empty() {
                    *error = Some(super::sign_in_verification_failure(failure, detail));
                }
                *pending = None;
            }
        }
        Event::LoginRecovered { failure } => {
            if pending.as_ref() == Some(failure) && error.as_ref() == Some(failure) {
                *error = None;
            }
            *pending = None;
        }
        // Even an identical later error is a new failure and invalidates the
        // old proof. No unrelated transcript/cache error or turn is cleared.
        Event::Error { .. }
        | Event::HistoryError(_)
        | Event::Reset { .. }
        | Event::Exited { .. }
        | Event::TurnStarted
        | Event::Request(_)
        | Event::Waiting(true)
        | Event::Status { busy: true, .. } => *pending = None,
        _ => {}
    }
}

fn recover_history_error(
    error: &mut Option<String>,
    history_error: &mut Option<String>,
    event: &Event,
) {
    match event {
        // A provider accepting a new turn recovers the preceding operation's
        // error. A failed history page has its own recovery contract.
        Event::TurnStarted if history_error.is_none() => *error = None,
        Event::HistoryError(message) => *history_error = Some(message.clone()),
        Event::HistoryRecovered => {
            if history_error
                .take()
                .as_ref()
                .is_some_and(|previous| error.as_ref() == Some(previous))
            {
                *error = None;
            }
        }
        Event::Error { .. } | Event::Reset { .. } | Event::Exited { .. } => *history_error = None,
        _ => {}
    }
}

/// Protocol regressions project through the same reducer as a resident actor.
#[cfg(test)]
pub(crate) fn project_events_for_test(state: &mut Snapshot, events: Vec<Event>) {
    let mut indices = state
        .items
        .iter()
        .enumerate()
        .map(|(index, item)| (item.id.clone(), index))
        .collect();
    let mut retired = Retired::default();
    for event in events {
        apply_projected_event(state, &mut indices, &mut retired, event, false);
    }
}

fn begin_turn_outcome(state: &mut Snapshot) {
    state.parent_turn_active = true;
    state.finished_at = None;
    state.turn_outcome = None;
    state.turn_awaits_outcome = true;
    state.reader_stop_accepted = false;
    state.unknown_turn_stopped_by_reader = false;
    say_turn_outcome(state);
}

/// Keeps how the parent's last turn ended, where a started turn is still
/// waiting to say so, and says it at once where the conversation is already
/// at rest. A message withdrawn before its turn started, or a second account
/// of a turn already settled, changes nothing. Whether `detail` changed.
fn record_turn_outcome(state: &mut Snapshot, outcome: crate::notifications::Kind) -> bool {
    if !std::mem::take(&mut state.turn_awaits_outcome) {
        return false;
    }
    state.turn_outcome = Some(outcome);
    state.unknown_turn_stopped_by_reader = std::mem::take(&mut state.reader_stop_accepted)
        && outcome == crate::notifications::Kind::Interrupted;
    say_turn_outcome(state)
}

/// Sets `detail` from what the provider last said and how the last turn
/// ended. At rest, a turn stopped or left without an outcome says so in the
/// words every client reads, whatever the provider calls its idle state: OMP
/// says "Ready" after any turn, and Claude "Claude is idle" after one that
/// went quiet without a result. Otherwise the provider's own words stand.
/// Whether `detail` changed.
fn say_turn_outcome(state: &mut Snapshot) -> bool {
    use crate::notifications::Kind;
    let said = match state.turn_outcome {
        _ if state.busy => None,
        Some(Kind::Interrupted) => Some(super::TURN_OUTCOME_UNKNOWN),
        Some(Kind::Cancelled) => Some(super::TURN_INTERRUPTED),
        _ => None,
    };
    let detail = match (said, &state.provider_detail) {
        (Some(said), _) => said,
        (None, Some(provider)) => provider.as_str(),
        (None, None) => return false,
    };
    if state.detail == detail {
        return false;
    }
    state.detail = detail.to_owned();
    true
}

#[cfg(test)]
fn apply_event(state: &mut Snapshot, indices: &mut BTreeMap<String, usize>, event: Event) {
    apply_projected_event(state, indices, &mut Retired::default(), event, false);
}

/// Finished subagents trimmed from the snapshot, kept without their
/// transcripts, so that a late frame from one lists it again as it was,
/// named and finished, rather than as a new nameless row that looks at work.
#[derive(Default)]
struct Retired {
    rows: HashMap<String, Subagent>,
    order: VecDeque<String>,
}

impl Retired {
    const LIMIT: usize = 256;

    fn insert(&mut self, mut agent: Subagent) {
        compact(&mut agent);
        let id = agent.id.clone();
        if self.rows.insert(id.clone(), agent).is_some() {
            self.order.retain(|retired| *retired != id);
        } else if self.order.len() == Self::LIMIT
            && let Some(oldest) = self.order.pop_front()
        {
            self.rows.remove(&oldest);
        }
        self.order.push_back(id);
    }

    fn take(&mut self, id: &str) -> Option<Subagent> {
        let agent = self.rows.remove(id)?;
        self.order.retain(|retired| retired != id);
        Some(agent)
    }

    fn clear(&mut self) {
        self.rows.clear();
        self.order.clear();
    }
}

fn apply_projected_event(
    state: &mut Snapshot,
    indices: &mut BTreeMap<String, usize>,
    retired: &mut Retired,
    event: Event,
    preview_observed: bool,
) {
    // Frame events have already reached the resident preview before Store.
    // Do not consume a restored start boundary or append a delta twice.
    if !preview_observed {
        Arc::make_mut(&mut state.notification_preview).observe(&event);
    }
    // A trimmed subagent heard from again is listed as it was, and what it
    // says next joins it.
    let heard = match &event {
        Event::Subagent { id, .. }
        | Event::SubagentItem { id, .. }
        | Event::SubagentTextDelta { id, .. }
        | Event::SubagentOutputDelta { id, .. } => Some(id),
        Event::SubagentMerged { into, .. } => Some(into),
        Event::SubagentRetired { id } => {
            retired.take(id);
            None
        }
        _ => None,
    };
    if let Some(agent) = heard.and_then(|id| retired.take(id)) {
        state.subagents.push(agent);
    }
    let child_copy_update = child_text_copy::prepare(state, &event);
    let latest_history = matches!(&event, Event::LatestHistory { .. });
    let child_changed = matches!(
        &event,
        Event::Subagent { .. }
            | Event::SubagentRetired { .. }
            | Event::SubagentItem { .. }
            | Event::SubagentTextDelta { .. }
            | Event::SubagentOutputDelta { .. }
            | Event::SubagentItemsRemoved { .. }
            | Event::SubagentMerged { .. }
            | Event::ToolSettlement {
                parent: Some(_),
                ..
            }
    );
    match event {
        Event::OutputDelta { id, offset, delta } => {
            if let Some(&index) = indices.get(&id) {
                let item = Arc::make_mut(&mut state.items[index]);
                let body = match &mut item.content {
                    ItemContent::Command { output, .. } | ItemContent::Tool { output, .. } => {
                        Some(output)
                    }
                    _ => None,
                };
                if let Some(body) = body.filter(|body| body.len() == offset) {
                    body.push_str(&delta);
                    let at = observed_at();
                    item.started_at = item.started_at.or(item.at).or(at);
                    item.at = at;
                }
            }
        }
        Event::TurnStarted => {
            state.prompt_suggestion = None;
            state.turn_generation = state.turn_generation.wrapping_add(1);
            begin_turn_outcome(state);
        }
        Event::TurnAdopted => {
            begin_turn_outcome(state);
        }
        Event::TurnSettled => {
            state.parent_turn_active = false;
        }
        Event::TurnFinished { outcome, .. } => {
            state.parent_turn_active = false;
            record_turn_outcome(state, outcome);
        }
        Event::ReaderStopAccepted => {
            if state.turn_awaits_outcome {
                state.reader_stop_accepted = true;
            }
        }
        Event::UnknownTurnRestored(outcome) => {
            if !state.turn_awaits_outcome
                && state.turn_outcome.is_none()
                && state.finished_at.is_none()
            {
                state.turn_outcome = Some(crate::notifications::Kind::Interrupted);
                state.finished_at = Some(outcome.finished_at);
                state.unknown_turn_stopped_by_reader = outcome.stopped_by_reader;
                say_turn_outcome(state);
            }
        }
        Event::TurnStartConfirmed | Event::Execution { .. } | Event::ToolInputDelta { .. } => {}
        Event::ItemsRemoved { ids } => {
            let removed: std::collections::BTreeSet<_> = ids.into_iter().collect();
            state.items.retain(|item| !removed.contains(&item.id));
            indices.clear();
            indices.extend(
                state
                    .items
                    .iter()
                    .enumerate()
                    .map(|(index, item)| (item.id.clone(), index)),
            );
        }
        Event::QueueChanged(messages) => state.queued_messages = messages,
        Event::SendNow(send_now) => state.send_now = send_now,
        Event::QueueRemoval(removal) => {
            state.queue_removals.push(removal);
            let excess = state
                .queue_removals
                .len()
                .saturating_sub(crate::chat::QueueRemoval::LIMIT);
            state.queue_removals.drain(..excess);
        }
        Event::HistoryLoading(loading) => state.history_loading = loading,
        Event::LatestHistoryStarted => state.history_loading = true,
        Event::HistoryError(message) => state.error = Some(message),
        Event::HistoryRecovered => {}
        Event::InterruptMode(mode) => state.interrupt_mode = Some(mode),
        Event::BranchPoints(points) => state.branch_points = points,
        Event::Forked(id) => state.forked = Some(id),
        Event::Reset { reason } => {
            state.parent_turn_active = false;
            state.finished_at = None;
            state.turn_outcome = None;
            state.turn_awaits_outcome = false;
            state.reader_stop_accepted = false;
            state.unknown_turn_stopped_by_reader = false;
            state.provider_detail = Some(reason.clone());
            state.prompt_suggestion = None;
            state.branch_points.clear();
            state.forked = None;
            state.interrupt_mode = None;
            state.queued_messages.clear();
            state.queue_removals.clear();
            state.send_now = None;
            state.items.clear();
            state.subagents.clear();
            indices.clear();
            retired.clear();
            state.requests.clear();
            // Where the conversation compacts is the session's setting, not
            // the cleared conversation's.
            state.usage = crate::chat::Usage {
                compact_limit: state.usage.compact_limit,
                ..Default::default()
            };
            state.session_id = None;
            state.title = None;
            state.provider_title_cleared = false;
            state.opening_title = None;
            state.has_earlier = false;
            state.has_later = false;
            state.history = Default::default();
            state.history_loading = false;
            state.detail = reason;
            state.busy = false;
            state.waiting = false;
            state.error = None;
            state.read_only_reason = None;
            state.plan.clear();
            state.permission_mode = None;
            state.permissions = None;
            state.permission_denials.clear();
        }
        Event::Session { id, title } => {
            if state.session_id.as_deref() != Some(id.as_str()) {
                state.prompt_suggestion = None;
                if state.session_id.is_some() {
                    state.opening_title = None;
                }
                state.title = title;
                state.provider_title_cleared = false;
            } else if title.is_some() {
                // Identity-only frames carry no new naming information.
                state.title = title;
                state.provider_title_cleared = false;
            }
            state.session_id = Some(id);
        }
        Event::ProviderTitleCleared { id } => {
            if state.session_id.as_ref() == Some(&id) {
                state.title = None;
                state.provider_title_cleared = true;
            }
        }
        Event::OpeningTitle(title) => state.opening_title = Some(title),
        Event::OpeningHistoryComplete => {}
        Event::Plan { steps } => state.plan = steps,
        // About the account rather than the conversation: `step` forwards it
        // to the surfaces before the store, so it never reaches a snapshot.
        Event::AccountUsage(_)
        | Event::AgentAddress(_)
        | Event::PromptCache(_)
        | Event::SideAnswer(_)
        | Event::LoginRecovered { .. }
        | Event::LoginVerificationFailed { .. } => {}
        Event::Capabilities(value) => state.capabilities = value,
        Event::PermissionMode(mode) => state.permission_mode = mode,
        Event::PermissionSettings(settings) => state.permissions = Some(settings),
        Event::PermissionDenied(mut denial) => {
            if let Some(previous) = state
                .permission_denials
                .iter_mut()
                .find(|old| old.tool_use_id == denial.tool_use_id)
            {
                if denial.tool_input.is_none() {
                    denial.tool_input = previous.tool_input.take();
                }
                if denial.reason.is_empty() {
                    denial.reason = std::mem::take(&mut previous.reason);
                }
                if denial.reason_type.is_none() {
                    denial.reason_type = previous.reason_type.take();
                }
                if denial.agent_id.is_none() {
                    denial.agent_id = previous.agent_id.take();
                }
                *previous = denial;
            } else {
                if state.permission_denials.len() >= super::PermissionDenial::LIMIT {
                    state.permission_denials.remove(0);
                }
                state.permission_denials.push(denial);
            }
        }
        Event::PermissionDenialDismissed { tool_use_id } => state
            .permission_denials
            .retain(|denial| denial.tool_use_id != tool_use_id),
        Event::Models {
            models,
            selected,
            reasoning,
            acp_reasoning_observed,
        } => {
            if !models.is_empty() {
                state.reasoning_observed_at = acp_reasoning_observed.map(|observed| {
                    let mut stamps = state.reasoning_observed_at.take().unwrap_or_default();
                    let stamps_mut = Arc::make_mut(&mut stamps);
                    stamps_mut.retain(|id, _| models.iter().any(|model| &model.id == id));
                    if let Some(now) = observed_at() {
                        stamps_mut.extend(observed.into_iter().map(|id| (id, now)));
                    }
                    stamps
                });
                state.models = models;
            }
            if selected.is_some() {
                state.selected_model = selected;
                state.reasoning = reasoning;
            } else if reasoning.is_some() {
                state.reasoning = reasoning;
            }
        }
        Event::ActiveModel(model) => state.active_model = model,
        Event::FastMode(value) => state.fast_mode = Some(value),
        Event::Commands(value) => state.commands = value,
        Event::Skills(value) => state.skills = value,
        Event::Item(mut item) => {
            // The adapters do not know wall-clock time, so the item is stamped
            // here, where the daemon actually observes the change.
            item.at = observed_at();
            item.started_at = item.at;
            if let Some(&index) = indices.get(&item.id) {
                item.started_at = state.items[index]
                    .started_at
                    .or(state.items[index].at)
                    .or(item.at);
                if let (
                    ItemContent::Tool { name, input, .. },
                    ItemContent::Tool {
                        name: old_name,
                        input: old_input,
                        ..
                    },
                ) = (&mut item.content, &state.items[index].content)
                {
                    if name.is_empty() {
                        name.clone_from(old_name);
                    }
                    if input.is_empty() {
                        input.clone_from(old_input);
                    }
                }
                state.items[index] = Arc::new(item);
            } else {
                indices.insert(item.id.clone(), state.items.len());
                state.items.push(Arc::new(item));
            }
        }
        Event::Subagent {
            id,
            kind,
            description,
            status,
            background,
            model,
            waiting,
            detail,
        } => {
            let agent = subagent(state, &id);
            if let Some(background) = background {
                agent.background = background;
            }
            if !kind.is_empty() {
                agent.kind = kind;
            }
            if !description.is_empty() {
                agent.description = description;
            }
            if let Some(model) = model {
                agent.model = Some(model);
            }
            if let Some(waiting) = waiting {
                agent.waiting = waiting;
            }
            let has_detail = detail.is_some();
            if let Some(detail) = detail {
                agent.detail = detail;
            }
            if let Some(status) = status {
                agent.status = status;
                if status != ToolStatus::Running {
                    agent.waiting = false;
                    if !has_detail {
                        agent.detail.clear();
                    }
                }
            }
        }
        Event::SubagentRetired { id } => {
            state.subagents.retain(|agent| agent.id != id);
        }
        Event::SubagentMerged { from, into } => {
            if let Some(index) = state.subagents.iter().position(|agent| agent.id == from) {
                let provisional = state.subagents.remove(index);
                let agent = subagent(state, &into);
                // An unresolved invocation has no child transcript yet.
                agent.items = provisional.items;
            }
        }
        Event::SubagentItem { id, mut item } => {
            item.at = observed_at();
            item.started_at = item.at;
            let agent = subagent(state, &id);
            if let Some(old) = agent.items.iter_mut().find(|old| old.id == item.id) {
                item.started_at = old.started_at.or(old.at).or(item.at);
                *old = Arc::new(item);
            } else {
                agent.items.push(Arc::new(item));
            }
            trim_subagent(agent);
        }
        Event::ToolSettlement {
            parent,
            id,
            status,
            exit_code,
            detail,
        } => {
            let settle = |item: &mut Arc<Item>| {
                Arc::make_mut(item).settle_tool(status, exit_code, detail, observed_at());
            };
            if let Some(parent) = parent {
                if let Some(agent) = state.subagents.iter_mut().find(|agent| agent.id == parent)
                    && let Some(item) = agent.items.iter_mut().find(|item| item.id == id)
                {
                    settle(item);
                    trim_subagent(agent);
                }
            } else if let Some(item) = indices
                .get(&id)
                .and_then(|&index| state.items.get_mut(index))
            {
                settle(item);
            }
        }
        Event::SubagentTextDelta {
            id,
            item_id,
            role,
            thinking,
            delta,
        } => {
            let agent = subagent(state, &id);
            if let Some(item) = agent.items.iter_mut().find(|item| item.id == item_id) {
                let item = Arc::make_mut(item);
                if let ItemContent::Text { text, .. } = &mut item.content {
                    text.push_str(&delta);
                    let at = observed_at();
                    item.started_at = item.started_at.or(item.at).or(at);
                    item.at = at;
                }
            } else {
                let at = observed_at();
                agent.items.push(Arc::new(Item {
                    id: item_id,
                    role,
                    content: ItemContent::Text {
                        text: delta,
                        thinking,
                        phase: Phase::Final,
                    },
                    started_at: at,
                    at,
                }));
            }
            trim_subagent(agent);
        }
        Event::SubagentOutputDelta {
            id,
            item_id,
            offset,
            delta,
        } => {
            if let Some(agent) = state.subagents.iter_mut().find(|agent| agent.id == id)
                && let Some(item) = agent.items.iter_mut().find(|item| item.id == item_id)
            {
                let item = Arc::make_mut(item);
                if let ItemContent::Command { output, .. } | ItemContent::Tool { output, .. } =
                    &mut item.content
                    && output.len() == offset
                {
                    output.push_str(&delta);
                    let at = observed_at();
                    item.started_at = item.started_at.or(item.at).or(at);
                    item.at = at;
                }
                trim_subagent(agent);
            }
        }
        Event::SubagentItemsRemoved { id, ids } => {
            if let Some(agent) = state.subagents.iter_mut().find(|agent| agent.id == id) {
                agent.items.retain(|item| !ids.contains(&item.id));
            }
        }
        Event::History {
            items, has_earlier, ..
        }
        | Event::LatestHistory {
            items, has_earlier, ..
        } => {
            state.history_loading = false;
            let mut run = Vec::new();
            let mut after = None;
            let mut seen = std::collections::BTreeSet::new();
            for item in items {
                if !seen.insert(item.id.clone()) {
                    continue;
                }
                if let Some(index) = state.items.iter().position(|cached| cached.id == item.id) {
                    state
                        .items
                        .splice(index..index, run.drain(..).map(Arc::new));
                    after = Some(item.id);
                } else {
                    run.push(item);
                }
            }
            let insertion = after
                .and_then(|id| {
                    state
                        .items
                        .iter()
                        .position(|item| item.id == id)
                        .map(|index| index + 1)
                })
                .unwrap_or(if latest_history { state.items.len() } else { 0 });
            state
                .items
                .splice(insertion..insertion, run.into_iter().map(Arc::new));
            indices.clear();
            indices.extend(
                state
                    .items
                    .iter()
                    .enumerate()
                    .map(|(index, item)| (item.id.clone(), index)),
            );
            state.has_earlier = has_earlier;
        }
        Event::TextDelta {
            id,
            role,
            thinking,
            delta,
        } => {
            let at = observed_at();
            if let Some(&index) = indices.get(&id) {
                let item = Arc::make_mut(&mut state.items[index]);
                if let ItemContent::Text { text, .. } = &mut item.content {
                    text.push_str(&delta);
                    item.started_at = item.started_at.or(item.at).or(at);
                    item.at = at;
                } else {
                    state.error = Some(format!(
                        "Provider reused non-text item ID {id} for a text delta"
                    ));
                }
            } else {
                indices.insert(id.clone(), state.items.len());
                state.items.push(Arc::new(Item {
                    id,
                    role,
                    // The delta stream carries no phase, so the item created to
                    // receive the text declares the default instead of guessing
                    // that an unfinished message is narration.
                    content: ItemContent::Text {
                        text: delta,
                        thinking,
                        phase: Phase::Final,
                    },
                    started_at: at,
                    at,
                }));
            }
        }
        Event::Request(request) => {
            if let Some(old) = state.requests.iter_mut().find(|r| r.id == request.id) {
                *old = request;
            } else {
                state.requests.push(request);
            }
        }
        Event::RequestResolved { id } => state.requests.retain(|request| request.id != id),
        Event::Waiting(waiting) => state.waiting = waiting,
        Event::BackgroundTasks(live) => state.background_tasks = live,
        Event::Schedule(schedule) => state.schedule = schedule,
        Event::Status { busy, detail } => {
            if busy {
                state.prompt_suggestion = None;
            }
            state.busy = busy;
            state.provider_detail = Some(detail);
            say_turn_outcome(state);
        }
        Event::ContextBudgetInvalidated => {
            state.usage.context_limit = 0;
            state.usage.compact_limit = None;
        }
        Event::Usage(value) => {
            if value.input_tokens != 0 {
                state.usage.input_tokens = value.input_tokens;
            }
            if value.output_tokens != 0 {
                state.usage.output_tokens = value.output_tokens;
            }
            if value.context_tokens != 0 {
                state.usage.context_tokens = value.context_tokens;
            }
            if value.context_limit != 0 {
                state.usage.context_limit = value.context_limit;
            }
            if value.cost_microusd.is_some() {
                state.usage.cost_microusd = value.cost_microusd;
            }
            if value.cost_estimate.is_some() {
                state.usage.cost_estimate = value.cost_estimate;
            }
            // Every reading states where the provider compacts as it knows it
            // then, and `None` says it doesn't compact early or hasn't said.
            state.usage.compact_limit = value.compact_limit;
        }
        Event::PromptSuggestion {
            session_id,
            source,
            text,
        } => {
            if !state.busy
                && !state.exited
                && state.session_id.as_deref() == Some(session_id.as_str())
                && crate::chat::PromptSuggestion::valid_text(&text)
            {
                state.prompt_suggestion = Some(crate::chat::PromptSuggestion {
                    session_id,
                    source,
                    turn_generation: state.turn_generation,
                    text,
                });
            }
        }
        Event::PromptSuggestionCleared => state.prompt_suggestion = None,
        Event::Composer { text } => state.composer = Some(text),
        Event::OpenUrl { url, instructions } => state.open_url = Some((url, instructions)),
        Event::Error { message, fatal } => {
            state.error = Some(message);
            if fatal {
                state.prompt_suggestion = None;
                state.busy = false;
                state.history_loading = false;
            }
        }
        Event::Exited { .. } => {
            state.prompt_suggestion = None;
            state.exited = true;
            // No turn is left to take what is queued, nor compaction to
            // wait for.
            state.send_now = None;
            state.compacting = false;
            for agent in &mut state.subagents {
                if agent.status == ToolStatus::Waiting {
                    agent.status = ToolStatus::Stopped;
                    agent.detail =
                        "The provider exited before its background work reported back".to_owned();
                }
            }
            state.waiting = false;
            state.busy = false;
            state.ready = false;
            state.history_loading = false;
            state.background_tasks = 0;
            // What the provider scheduled ran in its process. What cagents
            // keeps waits for the conversation to run again, and can be
            // stopped meanwhile.
            if !state.capabilities.stops_schedule {
                state.schedule = Default::default();
            } else if !state.schedule.is_empty() {
                state.schedule.paused = true;
            }
        }
        Event::ReadOnlyHistory { reason } => state.read_only_reason = Some(reason),
        Event::Ready(ready) => {
            if !ready {
                state.prompt_suggestion = None;
            }
            state.ready = ready;
        }
    }
    if child_changed {
        trim_subagents(state, retired);
    }
    child_text_copy::finish(state, child_copy_update);
}

/// Retires the actor's live subagents from its work and shutdown inventories.
fn stop_snapshot_subagents(state: &mut Snapshot) {
    for agent in &mut state.subagents {
        if agent.is_running() {
            agent.status = ToolStatus::Stopped;
            agent.waiting = false;
        }
    }
}

/// Marks unfinished transcript items as stopped after provider teardown,
/// copying only the items that change.
fn stop_snapshot_steps(state: &mut Snapshot) {
    stop_running_steps(&mut state.items);
    for agent in &mut state.subagents {
        stop_running_steps(&mut agent.items);
    }
}

fn stop_running_steps(items: &mut [Arc<Item>]) {
    let now = observed_at();
    for item in items {
        if item.content.status().is_some_and(ToolStatus::is_live) {
            let item = Arc::make_mut(item);
            if let Some(status) = item.content.status_mut() {
                *status = ToolStatus::Stopped;
                // It ended now, so its duration runs to the provider's exit.
                item.started_at = item.started_at.or(item.at);
                item.at = now;
            }
        }
    }
}

/// Running task identities authorize interruption and idle waits. Retiring
/// presentation history must never retire that ownership evidence. Keep only
/// the newest 32 rich child transcripts, with older active entries remaining
/// available for status and selective Stop. Rows themselves are small, so a
/// fleet's finished subagents stay listed, and counted, up to 256.
fn trim_subagents(state: &mut Snapshot, retired: &mut Retired) {
    const RICH_HISTORY: usize = 32;
    const ROWS: usize = Retired::LIMIT;
    // The provider bounds its unloaded listing separately. A catalog row,
    // running or settled, neither evicts a followed child's transcript nor
    // is itself retired: its notice would then recreate it as a nameless
    // child that only looks like it is working.
    let followed_history =
        |agent: &Subagent| !agent.listed_only() && agent.detail != crate::chat::UNLOADED_CHILD;
    let mut followed = state
        .subagents
        .iter()
        .filter(|agent| followed_history(agent))
        .count();
    while followed > ROWS {
        let Some(finished) = state
            .subagents
            .iter()
            .position(|agent| followed_history(agent) && !agent.is_live())
        else {
            break;
        };
        retired.insert(state.subagents.remove(finished));
        followed -= 1;
    }
    for agent in state
        .subagents
        .iter_mut()
        .rev()
        .filter(|agent| followed_history(agent))
        .skip(RICH_HISTORY)
    {
        compact(agent);
    }
}

/// A subagent past the newest, listed by its name and the start of its
/// task without its transcript, so that a fleet's rows stay small.
fn compact(agent: &mut Subagent) {
    const DESCRIPTION: usize = 512;
    agent.items.clear();
    if agent.description.len() > DESCRIPTION {
        let mut end = DESCRIPTION;
        while !agent.description.is_char_boundary(end) {
            end -= 1;
        }
        agent.description.truncate(end);
    }
}

fn subagent<'a>(state: &'a mut Snapshot, id: &str) -> &'a mut Subagent {
    if let Some(index) = state.subagents.iter().position(|agent| agent.id == id) {
        return &mut state.subagents[index];
    }
    state.subagents.push(Subagent {
        model: None,
        waiting: false,
        detail: String::new(),
        id: id.into(),
        kind: String::new(),
        description: String::new(),
        // Claude and OMP can deliver live child output before child metadata.
        // Codex declares an initial status when it admits a transcript.
        status: ToolStatus::Running,
        background: false,
        items: Vec::new(),
    });
    state.subagents.last_mut().expect("subagent was inserted")
}

const MAX_SUBAGENT_HISTORY_BYTES: usize = 64 * 1024;

fn trim_subagent(agent: &mut Subagent) {
    const MAX_ITEMS: usize = 64;
    if let Some(last) = agent.items.last_mut()
        && last.content.byte_len() > MAX_SUBAGENT_HISTORY_BYTES
        && child_diagnostics::marked(last)
    {
        child_diagnostics::project(Arc::make_mut(last));
    }
    if let Some(last) = agent.items.last_mut()
        && last.content.byte_len() > MAX_SUBAGENT_HISTORY_BYTES
    {
        Arc::make_mut(last).content = ItemContent::Text {
            text: "[This large item is available in the provider transcript.]".into(),
            thinking: false,
            phase: Phase::Commentary,
        };
    }
    let mut bytes = agent
        .items
        .iter()
        .map(|item| item.content.byte_len())
        .sum::<usize>();
    while agent.items.len() > MAX_ITEMS || bytes > MAX_SUBAGENT_HISTORY_BYTES {
        let removed = agent.items.remove(0);
        bytes = bytes.saturating_sub(removed.content.byte_len());
    }
}

/// Exercise a real protocol adapter through the live actor/store callback,
/// sampling content at attention publication rather than after the command.
#[cfg(test)]
pub(crate) fn notification_frame_for_test(
    adapter: Box<dyn Adapter>,
    frame: serde_json::Value,
    fail_store: bool,
) -> (
    crate::notifications::Evidence,
    crate::notifications::Content,
) {
    let mut receipts = notification_frames_for_test(adapter, vec![frame], fail_store);
    assert!(!receipts.is_empty(), "one authoritative outcome expected");
    receipts.remove(0)
}

/// A real provider adapter keeps its pending request map across frames, while
/// the actual actor/store publishes semantic waiting-context revisions.
#[cfg(test)]
pub(crate) fn notification_frames_for_test(
    adapter: Box<dyn Adapter>,
    frames: Vec<serde_json::Value>,
    fail_store: bool,
) -> Vec<(
    crate::notifications::Evidence,
    crate::notifications::Content,
)> {
    notification_frames_with_snapshot_for_test(adapter, frames, fail_store).0
}

#[cfg(test)]
pub(crate) fn notification_frames_with_snapshot_for_test(
    adapter: Box<dyn Adapter>,
    frames: Vec<serde_json::Value>,
    fail_store: bool,
) -> (
    Vec<(
        crate::notifications::Evidence,
        crate::notifications::Content,
    )>,
    Snapshot,
) {
    let (receipts, snapshot, ()) =
        notification_frames_with_probe_for_test(adapter, frames, fail_store, |_, _| ());
    (receipts, snapshot)
}

#[cfg(test)]
pub(crate) fn notification_frames_with_probe_for_test<R>(
    adapter: Box<dyn Adapter>,
    frames: Vec<serde_json::Value>,
    fail_store: bool,
    probe: impl FnOnce(
        &Snapshot,
        &dyn Fn(&super::TextCopySource, u64) -> Result<super::TextCopyPage, String>,
    ) -> R,
) -> (
    Vec<(
        crate::notifications::Evidence,
        crate::notifications::Content,
    )>,
    Snapshot,
    R,
) {
    assert!(!frames.is_empty() && frames.len() <= 32);
    let count = frames.len();
    struct Frame {
        adapter: Box<dyn Adapter>,
        frames: std::collections::VecDeque<serde_json::Value>,
        interrupted: Arc<AtomicBool>,
    }
    impl Adapter for Frame {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step {
                events: vec![Event::Ready(true), Event::TurnStarted],
                ..Default::default()
            })
        }
        fn command(&mut self, command: Command) -> Result<Step, String> {
            match command {
                Command::Refresh => self
                    .adapter
                    .receive(self.frames.pop_front().ok_or("fixture frames consumed")?),
                Command::Interrupt if self.frames.is_empty() => {
                    // The script has no live provider work. A busy captured
                    // snapshot still needs an explicit fixture teardown ACK;
                    // never consume another provider frame or emit an outcome.
                    self.interrupted.store(true, Ordering::Release);
                    Ok(Step {
                        events: vec![Event::Status {
                            busy: false,
                            detail: "Fixture interruption acknowledged".into(),
                        }],
                        ..Step::default()
                    })
                }
                _ => Err("fixture accepts scripted Refresh and final Interrupt only".into()),
            }
        }
        fn receive(&mut self, _: serde_json::Value) -> Result<Step, String> {
            Ok(Step::default())
        }
    }
    let directory = tempfile::tempdir().unwrap();
    let spec = ProcessSpec {
        stdout_noise: None,
        followed: false,
        execution: None,
        messages: None,
        unset_environment: Default::default(),
        transport: TransportSpec::JsonLines,
        program: "/bin/cat".into(),
        arguments: vec![],
        working_directory: directory.path().into(),
        environment: BTreeMap::new(),
    };
    let interrupted = Arc::new(AtomicBool::new(false));
    let mut adapter: Box<dyn Adapter> = Box::new(Frame {
        adapter,
        frames: frames.into(),
        interrupted: interrupted.clone(),
    });
    let mut initial = adapter.initialize().unwrap();
    let store = preflight(&spec, &mut initial).unwrap();
    let (send, receive) = crossbeam_channel::bounded(64);
    let handle = LocalHandle::start(spec, adapter, initial, store, None, move |update| {
        if let Update::AttentionContext { evidence, content } = update {
            let _ = send.try_send((
                evidence,
                content.expect("fixture fits the bounded frame context budget"),
            ));
        }
    })
    .unwrap();
    handle.check_update_readiness().unwrap();
    if fail_store {
        handle.0.store.lock().unwrap().read_only_for_test().unwrap();
    }
    let commands: Vec<_> = (0..count)
        .map(|_| handle.command(Command::Refresh))
        .collect();
    let first = receive.recv_timeout(Duration::from_secs(2));
    let later: Vec<_> = receive.try_iter().collect();
    // Parent items belong to the transcript Store, so the resident metadata
    // alone is not a client snapshot. Hydrate through the normal read boundary
    // before probing original-copy sources and capturing pre-teardown state.
    let snapshot = handle.snapshot(None).unwrap();
    // Collect observations before teardown; callers assert them only after
    // the existing process cleanup/completion guards below have succeeded.
    let probed = probe(&snapshot, &|source, offset| {
        handle.text_copy(source, offset)
    });
    // Retire the actual process before asserting any result, including the
    // missing-callback/error paths, just as the one-frame fixture did.
    let closed = handle.close();
    for (index, command) in commands.into_iter().enumerate() {
        if fail_store && index + 1 == count {
            let error =
                command.expect_err("readonly SQLite must reject the final write-bearing item");
            assert!(
                error.contains("readonly") || error.contains("read-only"),
                "unexpected injected store failure: {error}"
            );
        } else {
            command.unwrap();
        }
    }
    closed.unwrap();
    if snapshot.busy && !snapshot.exited && snapshot.error.is_none() && !fail_store {
        assert!(
            interrupted.load(Ordering::Acquire),
            "a healthy busy fixture must acknowledge teardown explicitly"
        );
        assert!(
            handle.failure().is_none(),
            "fixture teardown must not wait for an interruption timeout: {:?}",
            handle.failure()
        );
        let teardown_receipts: Vec<_> = receive.try_iter().collect();
        assert!(
            teardown_receipts.is_empty(),
            "fixture teardown cannot invent provider attention: {teardown_receipts:?}"
        );
    }
    assert!(
        handle.is_completed(),
        "real fixture process teardown must still be proved"
    );
    let mut receipts = vec![first.expect("real adapter must publish an outcome through the actor")];
    receipts.extend(later);
    (receipts, snapshot, probed)
}

#[cfg(test)]
mod tests;

/// Explicit retained-helper dispatch after Rust runtime initialization.
pub fn run_retained_helper_if_requested() -> Option<Result<std::process::ExitCode, String>> {
    retained_actor::transport::run_helper_if_requested()
}
