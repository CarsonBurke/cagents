pub(super) mod execution;
pub(super) mod inventory;
#[cfg(all(test, target_os = "linux"))]
mod paired_upgrade_tests;
mod presentation;
mod removal;
mod retention;
pub(super) use retention::Retirement;
mod setup_restore;
mod subscriptions;
mod transcript;
pub(super) use presentation::snapshot as client_snapshot;
#[cfg(test)]
use std::fs;
use std::{
    cell::Cell,
    collections::{BTreeMap, BTreeSet, HashSet, VecDeque},
    path::PathBuf,
    sync::{
        Arc, Mutex, OnceLock, Weak,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use subscriptions::Subscriptions;
#[cfg(test)]
pub(super) use transcript::before_metadata_read;
pub(super) use transcript::{DescriptorProjection, resolve_current_transcript};

#[cfg(test)]
use crate::workspace_model::WorkspaceModel;
use crate::{
    model::{
        CardId, HostSessionProof, TerminalContinuity, TerminalExit, TerminalId, TerminalSession,
    },
    terminal::{RenderSnapshot, TerminalConfig, TerminalEvent, TerminalHandle, TerminalSendError},
    terminal_ipc::{
        MobileBridgeEndpoints, MobileWatch, PROTOCOL_VERSION, ProtocolError, ProtocolErrorCode,
        ServerEnvelope, ServerMessage, ShutdownCapability, ShutdownOperation, ShutdownOutcome,
        ShutdownPreflight, StartupState, TerminalDescriptor, TerminalSnapshot,
        TerminalSpawnOptions, TerminalVisibility, WireTerminalEvent,
    },
    workspace_model::{ModelEdit, views::CapturedTerminalSource},
};

use super::delivery::{DEFAULT_CLIENT_QUEUE_CAPACITY, DeliveryQueue, Outbound, publish};
pub(super) mod update;

const EVENT_REPLAY_CAPACITY: usize = 256;
pub(super) const MAX_TERMINALS: usize = 1024;
const SHUTDOWN_CONFIRMATION_TTL: Duration = Duration::from_secs(60);
const MAX_SHUTDOWN_CAPABILITIES: usize = 32;

pub(super) const RETAINED_CHILD_CLEANUP_MESSAGE: &str = "Original helper cleanup is still retained or quarantined outside the session inventory; termination was not requested. Wait for exact cleanup, or resolve retained ownership diagnostics before retrying.";
pub(super) const LOCAL_STARTUP_CLEANUP_MESSAGE: &str = "A failed native start still owns cleanup. Retry or close that conversation before shutdown or upgrade.";

/// Why the shared model cannot be served.
///
/// Reported rather than answered with an empty model: an empty model is a
/// meaningful answer - no window has seeded the registry yet - and a window
/// that believed it would offer to donate its state over and over.
fn missing_registry() -> ProtocolError {
    ProtocolError::new(
        ProtocolErrorCode::Internal,
        crate::workspace_model::REGISTRY_UNAVAILABLE,
        false,
    )
}

fn model_unavailable(error: String) -> ProtocolError {
    ProtocolError::new(ProtocolErrorCode::Internal, error, false)
}

pub(crate) type ClientId = u64;

#[cfg(target_os = "linux")]
#[derive(Clone, Copy, Eq, PartialEq)]
enum ReopeningModelWatch {
    Offered,
    Accepted,
    Observing,
}
/// The host handle shared across client workers, chat actors, and services.
///
/// [`Self::state`] carries the global [`HostMutex`](super::lock::HostMutex) for
/// state that coordinates across terminals, clients, and lifecycle phases; see
/// [`super::lock`]. Independent, leaf-locked or immutable subsystems live beside
/// it so callers do not serialize on `HostMutex<HostState>` just to reach them.
pub(crate) struct HostLock {
    state: Arc<super::lock::HostMutex<HostState>>,
    proof: Arc<HostSessionProof>,
    execution: execution::ExecutionCoordination,
    device_stats: super::device_stats::Watch,
    rollouts: Arc<super::agent_execution::Rollouts>,
    phone_watch: Arc<super::notifications::phone_watch::PhoneWatch>,
    mail_posted: Arc<super::model::MailPosted>,
}

impl HostLock {
    pub(crate) fn new(state: HostState) -> Self {
        let proof = Arc::clone(&state.proof);
        let execution = state.execution.clone();
        let device_stats = state.device_stats.clone();
        let rollouts = Arc::clone(&state.rollouts);
        let phone_watch = Arc::clone(&state.phone_watch);
        let mail_posted = Arc::clone(&state.mail_posted);
        Self {
            state: Arc::new(super::lock::HostMutex::new(state)),
            proof,
            execution,
            device_stats,
            rollouts,
            phone_watch,
            mail_posted,
        }
    }

    pub(crate) fn watch(&self, limit: Duration) -> std::io::Result<super::lock::StallWatch> {
        self.state.watch(limit)
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn proof(&self) -> &HostSessionProof {
        &self.proof
    }

    pub(crate) fn proof_arc(&self) -> Arc<HostSessionProof> {
        Arc::clone(&self.proof)
    }

    pub(in crate::host) fn execution(&self) -> &execution::ExecutionCoordination {
        &self.execution
    }

    pub(in crate::host) fn device_stats(&self) -> &super::device_stats::Watch {
        &self.device_stats
    }

    pub(in crate::host) fn rollouts(&self) -> &Arc<super::agent_execution::Rollouts> {
        &self.rollouts
    }

    pub(in crate::host) fn phone_watch(
        &self,
    ) -> &Arc<super::notifications::phone_watch::PhoneWatch> {
        &self.phone_watch
    }

    pub(in crate::host) fn mail_posted(&self) -> &Arc<super::model::MailPosted> {
        &self.mail_posted
    }
}

impl std::ops::Deref for HostLock {
    type Target = super::lock::HostMutex<HostState>;

    fn deref(&self) -> &Self::Target {
        &self.state
    }
}

pub(crate) type SharedHost = Arc<HostLock>;

#[cfg(test)]
thread_local! {
    pub(super) static AFTER_SPAWN_RESERVATION: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

pub(crate) struct TerminalRecord {
    screen_lost_after_crash: bool,
    /// Finite presentation revisions outlive disconnected viewports. Hidden
    /// reconnects suppress replay instead of sending their retained revision.
    presentation_watermark: u64,
    pub(super) session: TerminalSession,
    /// The exact pane and source that handed this worker its conversation.
    /// Kept with the replacement so one window's durable ACK cannot hide the
    /// handoff from another recovering its own saved copy.
    pub(super) chat_handoff: Option<(crate::model::CardId, TerminalId)>,
    pub(super) handle: TerminalHandle,
    pub(super) execution_environment: Option<crate::terminal_ipc::ChatExecutionEnvironment>,
    /// The actual validated worker command, independent of its issued pane.
    execution_recipe: Option<crate::model::LaunchRecipe>,
    options: TerminalSpawnOptions,
    lineage: Option<crate::terminal_ipc::TerminalLineage>,
    upgrade_sources: Vec<TerminalSession>,
    upgrade_relaunches: Vec<crate::terminal_ipc::UpgradeRelaunch>,
    running: bool,
    completion_observed: bool,
    last_exit: Option<TerminalExit>,
    event_sequence: u64,
    events: VecDeque<(u64, WireTerminalEvent)>,
    /// Stable provider metadata must survive eviction from the transition log.
    conversation_title: Option<(u64, String)>,
    /// Actual OSC/display title, separate from provider conversation metadata.
    display_title: Option<String>,
    working_directory: Option<(u64, PathBuf)>,
    /// The provider last reported running here, which decides whether the
    /// courier can alert this terminal. Its working state does not matter.
    agent_provider: Option<crate::agent::Provider>,
}

impl TerminalRecord {
    pub(super) fn set_resume_hint(&mut self, hint: Option<&str>) -> bool {
        if self.session.resume_hint.as_deref() == hint {
            return false;
        }
        self.session.resume_hint = hint.map(str::to_owned);
        true
    }

    pub(super) fn execution_launch(&self) -> &crate::model::LaunchRecipe {
        self.execution_recipe
            .as_ref()
            .unwrap_or(&self.session.launch)
    }

    /// The title the provider last set, for the session directory.
    pub(super) fn conversation_title(&self) -> Option<&str> {
        self.conversation_title
            .as_ref()
            .map(|(_, title)| title.as_str())
    }

    /// The title the terminal last set, as its pane shows it.
    pub(super) fn display_title(&self) -> Option<&str> {
        self.display_title.as_deref()
    }

    /// What that title calls the agent last reported running here.
    fn agent_terminal_title(&self) -> Option<&str> {
        self.agent_provider?
            .terminal_title(self.display_title.as_deref()?, self.current_directory())
    }

    /// The shell-reported working directory, falling back to the launch one.
    pub(super) fn current_directory(&self) -> &std::path::Path {
        self.working_directory
            .as_ref()
            .map_or(&self.session.launch.working_directory, |(_, path)| path)
    }
}

struct PendingPublication {
    handle: TerminalHandle,
    source: TerminalSession,
    pane: Option<crate::model::CardId>,
    original: PublicationSource,
    reservation: Option<super::workspace::PendingTerminal>,
    #[cfg(target_os = "linux")]
    deferred_workspace: bool,
}

enum PublicationSource {
    Observed(Option<(crate::model::CardId, u64)>),
    /// Staging an existing PTY did not open the model writer.
    AfterSelection,
}

struct MobileSubscription {
    topic: MobileWatch,
    /// At most one edge outstanding until this watcher begins another read.
    /// HostState serializes access to the credit with both reads and writes.
    pending: Cell<bool>,
}

struct ClientPeer {
    pid: Option<u32>,
    requires_session_authority: bool,
    /// What the daemon saw of the peer's process inside a terminal.
    presenter: Option<std::sync::Arc<crate::agent_execution::Presenter>>,
}

#[cfg(target_os = "linux")]
struct DeferredTerminalAuthority {
    worker: TerminalHandle,
    source: TerminalSession,
    previous: Vec<TerminalSession>,
}

/// Open the workspace connections before making any of them visible to callers.
pub(super) struct WorkspaceConnections {
    model: super::model::Registry,
    workspace: Option<Arc<Mutex<super::model::Registry>>>,
    execution: Option<Arc<Mutex<super::model::Registry>>>,
    mailbox_seal: Option<Arc<crate::agent_execution::mailbox::Seal>>,
    delivered_frames: Option<Arc<super::model::DeliveredFrames>>,
}

impl WorkspaceConnections {
    pub(super) fn open(model: super::model::Registry) -> Self {
        let mailbox_seal = match model.mailbox_key() {
            Ok(key) => Some(Arc::new(crate::agent_execution::mailbox::Seal::new(key))),
            Err(error) => {
                tracing::error!(%error, "cannot read the mailbox key; messages are unavailable");
                None
            }
        };
        let delivered_frames = match model.open_delivered_frames() {
            Ok(frames) => Some(Arc::new(frames)),
            Err(error) => {
                tracing::error!(%error, "cannot open delivered mailbox frames");
                None
            }
        };
        let open = |writer| match model.execution_connection() {
            Ok(connection) => Some(Arc::new(Mutex::new(connection))),
            Err(error) => {
                tracing::error!(%error, writer, "cannot open the workspace registry writer");
                None
            }
        };
        let execution = open("agent execution");
        let workspace = open("workspace model");
        Self {
            model,
            workspace,
            execution,
            mailbox_seal,
            delivered_frames,
        }
    }

    pub(super) fn writers_available(&self) -> bool {
        self.execution.is_some() && self.workspace.is_some()
    }

    #[cfg(target_os = "linux")]
    pub(super) fn execution_writer(&mut self) -> Option<&mut super::model::Registry> {
        let connection = Arc::get_mut(self.execution.as_mut()?)?;
        Some(connection.get_mut().unwrap_or_else(|p| p.into_inner()))
    }

    pub(super) fn durable(&self) -> bool {
        self.mailbox_seal.is_some() && self.writers_available()
    }
}

pub(crate) struct HostState {
    recover_holders: bool,
    pub(super) recovery_socket: Option<PathBuf>,
    #[cfg(test)]
    pub(super) terminal_recovery_proc_root: Option<PathBuf>,
    /// Shared, never mutated: a redraw broadcast hands the same proof to every
    /// subscriber's queue, and cloning three `String`s per subscriber per frame
    /// made per-frame allocation scale with the number of attached views.
    proof: Arc<HostSessionProof>,
    pub(super) device_id: Option<crate::device::DeviceId>,
    /// Where this daemon allocates each Codex conversation's own listener.
    pub(super) codex_listeners: super::chat::CodexListenerRoots,
    pub(super) terminals: BTreeMap<TerminalId, TerminalRecord>,
    terminal_completions: retention::Completions,
    pub(super) terminal_retirements: BTreeMap<TerminalId, Retirement>,
    spawning: BTreeSet<TerminalId>,
    /// The transcript each spawning terminal's worker opens, kept with its
    /// reservation until the terminal's record carries it.
    spawning_transcripts: BTreeMap<TerminalId, PathBuf>,
    /// What each terminal still spawning will run, so a Close can tell one
    /// about to start a Codex CLI on its conversation.
    spawning_terminals: BTreeMap<TerminalId, TerminalSession>,
    /// Terminal source and lineage protected while its retained chat closes.
    retained_terminal_closes: BTreeMap<TerminalId, TerminalId>,
    /// Terminals a chat is returning to, each by the chat whose claim covers
    /// it while it spawns.
    pub(super) handoff_terminals: BTreeMap<TerminalId, TerminalId>,
    /// Actual parent-owned records installed before an adoption commit. They
    /// remain listed and explicitly closeable if confirmation is unavailable.
    startup_custody: BTreeSet<TerminalId>,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) publishing_startup: bool,
    #[cfg(target_os = "macos")]
    parked_update: Option<ParkedUpdate>,
    publication_pending: BTreeMap<TerminalId, PendingPublication>,
    /// Missing original owners after an acknowledged incomplete update. Their
    /// saved pane recipes are evidence, never automatic execution authority.
    paused_update_terminals: BTreeSet<TerminalId>,
    startup_recovery: Option<String>,
    /// Immutable accepted inventory survives a failed final unlink/fsync as
    /// well as its Store handle. This is live custody, not a durable retry or
    /// permission to replay any recipe.
    retained_startup_checkpoint: Option<crate::upgrade::handoff::Checkpoint>,
    /// What this daemon started while startup recovery held original
    /// ownership, which that hold therefore does not cover.
    pub(super) recovery_independence: super::recovery_admission::Independence,
    #[cfg(test)]
    pub(super) test_fail_startup_commit: Option<TerminalId>,
    #[cfg(test)]
    test_checkpoint_failure_at: Option<(TerminalId, PathBuf)>,
    /// Covers the interval before a login's live TerminalRecord exists.
    browser_logins_spawning: BTreeSet<TerminalId>,
    pub(super) clients: BTreeMap<ClientId, Arc<DeliveryQueue>>,
    /// Connections that asked for terminal-inventory edges. A client that never
    /// asked receives none, which is what keeps every strict request/response
    /// client free of unsolicited frames.
    watchers: BTreeSet<ClientId>,
    /// The durable shared sidebar model, installed by the daemon's entry point.
    ///
    /// `None` when its store could not be opened, and deliberately not an empty
    /// model: a window reads an empty model as "no window has seeded this yet"
    /// and answers by donating its own state, so serving one from a broken store
    /// would invite every window to re-seed on every connection. A failure is
    /// reported instead, and terminals keep working meanwhile.
    model: Option<super::model::Registry>,
    /// A managed replacement serves its adopted owners while reopening the
    /// workspace. This is separate from the startup custody hold.
    #[cfg(target_os = "linux")]
    pub(super) workspace_reopening: bool,
    #[cfg(target_os = "linux")]
    workspace_deferred_terminals: BTreeMap<TerminalId, DeferredTerminalAuthority>,
    #[cfg(target_os = "linux")]
    pub(super) workspace_deferred_native: BTreeMap<TerminalId, uuid::Uuid>,
    #[cfg(target_os = "linux")]
    pub(super) workspace_deferred_interaction: BTreeMap<TerminalId, uuid::Uuid>,
    /// Layout persistence and hydration never borrow the global terminal lock.
    pub(super) workspace_registry: Option<Arc<Mutex<super::model::Registry>>>,
    pub(super) channel_titles: Option<super::workspace::titles::Updates>,
    pub(super) execution_registry: Option<Arc<Mutex<super::model::Registry>>>,
    /// Connections that authenticated as an agent session, and its lineage.
    pub(super) agent_clients: BTreeMap<ClientId, crate::agent_execution::Lineage>,
    /// The capability each of those connections authenticated with last,
    /// from which its own permission ceiling is read.
    pub(super) agent_client_authorities: BTreeMap<ClientId, crate::agent_execution::Authority>,
    /// What linked computers' sessions hold on their connections.
    pub(super) peers: super::device_trust::Peers,
    /// The CDP endpoint agents drive their browser panes through, once one
    /// asked for it.
    pub(super) browser_cdp: Option<Arc<super::browser_cdp::Bridge>>,
    pub(super) automations: Option<super::automations::Handle>,
    /// Answers prompts with the automations that answer them.
    pub(super) prompt_answering: Option<super::automations::prompts::Handle>,
    /// Keeps and runs the schedules native chats set through cagents.
    pub(super) schedules: Option<super::schedules::Handle>,
    /// Why the schedules service could not start, if it could not.
    pub(super) schedules_failed: Option<String>,
    /// Answers Work board reads; absent before startup and after shutdown.
    pub(super) work: Option<super::work::Handle>,
    pub(super) candidates: Option<super::candidates::Handle>,
    /// Recent parsed Codex transcripts shared by the daemon's request workers.
    pub(super) rollouts: Arc<super::agent_execution::Rollouts>,
    /// The connections watching the device's load, and its sampler.
    pub(super) device_stats: super::device_stats::Watch,
    /// Wakes the courier that hands messages to idle conversations.
    pub(super) mailbox: Option<super::agent_execution::mailbox::Handle>,
    /// The legacy verifier and recipient-bound records for courier prompts.
    pub(super) mailbox_seal: Option<Arc<crate::agent_execution::mailbox::Seal>>,
    pub(super) delivered_frames: Option<Arc<super::model::DeliveredFrames>>,
    /// Signalled when mail is left, and when the daemon begins to stop, so a
    /// linked computer's watch for its sessions' mail answers.
    pub(super) mail_posted: Arc<super::model::MailPosted>,
    /// Lock-independent coordination for agent execution gates, reopened-run
    /// receipts, and console run acknowledgements. Shared with [`HostLock`] so
    /// external callers never need `HostMutex<HostState>`, while cleanup paths
    /// on `HostState` can still clear terminal entries atomically.
    pub(super) execution: execution::ExecutionCoordination,
    /// Exact work receipts retained for adopted restarts. Closing a restart
    /// that took no work leaves its agent stopped for a later resume.
    pub(super) idle_adoptions: BTreeMap<TerminalId, super::agent_execution::ChatWork>,
    /// Work sent to each resident instance, including before agent adoption.
    pub(super) chat_work_instances:
        BTreeMap<TerminalId, (uuid::Uuid, super::agent_execution::ChatWork)>,
    /// Precisely settled automation attachments whose final diagnostics stay
    /// readable after their provider and any paired console have stopped.
    stopped_automation_chats: BTreeMap<TerminalId, uuid::Uuid>,
    /// Conditional provider closes awaiting a definitive outcome.
    pub(super) retiring_providers:
        BTreeMap<TerminalId, Arc<super::chat::capacity::provider_retirement::Completion>>,
    /// The provider process in each terminal that showed, by calling it, that
    /// it runs the hook cagents installs for it. Lost with the daemon; the
    /// provider's next hook call shows it again.
    pub(super) terminal_hooks:
        BTreeMap<TerminalId, super::agent_execution::mailbox::TerminalHookProof>,
    pub(super) execution_startups: BTreeMap<
        crate::model::AgentId,
        (
            crate::agent_execution::HostedSession,
            Arc<crate::chat::protocol::ExecutionContext>,
        ),
    >,
    /// Connections that asked for shared-model edges, kept separately from
    /// `watchers` because watching terminals and watching the model are
    /// independent subscriptions with independent clients - the CLI reads the
    /// model without subscribing at all.
    model_watchers: BTreeSet<ClientId>,
    /// Observers reading the last committed registry while its writer opens.
    /// They reconnect for a baseline that includes startup reconciliation.
    #[cfg(target_os = "linux")]
    reopening_model_watchers: BTreeMap<ClientId, ReopeningModelWatch>,
    client_peers: BTreeMap<ClientId, ClientPeer>,
    pub(super) notifications: Option<super::notifications::Handle>,
    pub(super) mobile_relay: Option<super::notifications::mobile_relay::Handle>,
    pub(super) notification_closed: BTreeSet<TerminalId>,
    notification_watchers: BTreeMap<ClientId, crate::notifications::Presence>,
    mobile_watchers: BTreeMap<ClientId, MobileSubscription>,
    mobile_bridges: BTreeMap<ClientId, MobileBridgeEndpoints>,
    /// Which paired phones the mobile bridges' connections watch for; push
    /// wake reads it on its own thread.
    pub(super) phone_watch: Arc<super::notifications::phone_watch::PhoneWatch>,
    notification_activation:
        BTreeMap<crate::notifications::Destination, crate::notifications::Target>,
    subscriptions: Subscriptions,
    last_viewport_epoch: u64,
    pub(super) shutting_down: bool,
    shutdown_requested: bool,
    shutdown_signal: tokio::sync::watch::Sender<()>,
    /// Ordinary exit has closed new child reservations but still owns exact
    /// preexisting tickets. This is independent of terminal/model inventory.
    ordinary_exit_control_pending: bool,
    ordinary_exit_cleanup_pending: bool,
    ordinary_exit_cleanup_failure: Option<u8>,
    ordinary_exit_cleanup_retry: bool,
    /// Registration and the final delivery snapshot share this HostState lock.
    /// A client thread accepted before the seal may register only as closed.
    ordinary_exit_registration_closed: bool,
    /// An admitted checked Close owns its correlated reply through queueing.
    /// Its terminal may be the final startup owner blocking ordinary exit.
    custody_replies: BTreeSet<ClientId>,
    pub(super) inventory_generation: u64,
    terminal_list_cursors: BTreeMap<ClientId, inventory::Cursor>,

    pub(super) tally_updates: Arc<tokio::sync::Notify>,
    published_terminal_workers: removal::PublishedWorkers,
    shutdown_capabilities: VecDeque<(ShutdownCapability, Instant)>,
    pub(super) native_chat_capacity: usize,
    /// How long each provider account's prompt caches last, as observed.
    pub(super) prompt_cache: Arc<super::agent_execution::prompt_cache::Calibration>,
    /// Keyed sends survive replacement of a chat's process or attachment.
    pub(super) chat_deliveries: Option<Arc<crate::chat::runtime::Deliveries>>,
    pub(super) chats: BTreeMap<TerminalId, super::chat::Record>,
    /// The attached windows holding follow-ups the person wrote for each
    /// conversation's next turn, which the courier lets go first.
    pub(super) held_followups: BTreeMap<TerminalId, BTreeSet<ClientId>>,
    pub(super) background_chat_closes: Option<Arc<super::chat::background_close::Journal>>,
    pub(super) chat_handoffs: BTreeMap<TerminalId, super::chat::TerminalHandoff>,
    /// The exact source a handoff stopped and the execution that may resume it.
    pub(super) direct_chat_resumes: BTreeMap<TerminalId, super::chat::DirectResume>,
    pub(super) chat_spawning: BTreeMap<TerminalId, crate::chat::Session>,
    /// Terminal handoffs may resolve a different transcript than the request named.
    pub(super) transcript_handoffs: usize,
    /// Resident releases fence an allocation without advertising a new owner.
    pub(super) chat_releases: BTreeSet<TerminalId>,
    /// Subset of transition reservations that retire an exact original source.
    pub(super) chat_close_reservations: BTreeMap<TerminalId, super::chat::capacity::CloseRemoval>,
    pub(super) pane_chat_starts: BTreeMap<CardId, super::chat::pane_start::Claim>,
    /// Private inventory exclusions for exact historical cleanup reservations.
    pub(super) historical_chat_retirements: BTreeMap<TerminalId, crate::chat::Session>,
    pub(super) chat_bindings: BTreeMap<TerminalId, super::chat::PendingBinding>,
    pub(super) native_closing: BTreeMap<TerminalId, super::chat::NativeClose>,
    pub(super) native_actor_outcomes: Option<super::chat::retained_actor::Broker>,
    pub(super) native_execution_observations: super::agent_execution::observations::Pending,
    pub(super) native_actor_startups: BTreeMap<TerminalId, super::chat::retained_actor::Startup>,
    pub(super) native_adoption_failures: super::chat::AdoptionFailures,
    pub(crate) agent_observer: Arc<crate::agent::observe::Observer>,
    pub(super) agent_activity_wake: Arc<super::activity::Wake>,
    /// Provider listings running outside the control gate.
    pub(super) agent_probes: Arc<super::activity::Probes>,
    /// Exclusive upgrade barrier; ordinary client operations remain concurrent.
    pub(super) control_gate: Arc<super::control_gate::ControlGate>,
    pub(super) account_lifecycle: super::account_lifecycle::Reservations,
    pub(super) worktree_removals: super::worktree_removal::Reservations,
    upgrade: Option<PreparedUpgrade>,
    pub(super) upgrade_chats: BTreeMap<TerminalId, Vec<crate::upgrade::handoff::ChatSource>>,
    pub(super) chat_resolutions: BTreeMap<ClientId, super::chat::upgrade_resolution::Attempt>,
    pub(super) history_retirement: Option<std::sync::mpsc::SyncSender<()>>,
    pub(super) exited_queue_transfers: super::chat::queue_transfer::Transfers,
    pub(super) chat_inventory_transfers: super::chat::inventory::Transfers,
    pub(super) exited_queue_archive: Arc<super::chat::queue_transfer::Archive>,
    /// Where this daemon's upgrade handoff keeps durable evidence, including
    /// retained conversations a restore could not reattach.
    pub(super) upgrade_evidence: Option<Arc<crate::upgrade::handoff::Store>>,
}

/// A checkpoint saved and awaiting this daemon's exit.
struct PreparedUpgrade {
    store: crate::upgrade::handoff::Store,
    checkpoint: crate::upgrade::handoff::Checkpoint,
    /// The relaunched terminals' processes, stopped only once the checkpoint
    /// is final.
    frozen: Vec<crate::terminal::UpgradeSnapshot>,
    relaunch_agents: bool,
    /// Where carried terminals' holders wait, prepared before the checkpoint.
    holders: Option<std::path::PathBuf>,
    /// Exact registered owners promised uninterrupted process continuity by a
    /// confirmed update. Errors must orphan these owners, never release them.
    continuing: Vec<TerminalHandle>,
    /// Stable lossless reader/input cuts remain reversible until every carry
    /// or emergency preservation outcome has settled, including final-save failure.
    prepared_input: Vec<PreparedTerminalInput>,
}

/// A unique reversible PTY cut, separate from the existing pidfd process
/// freezes. Cancellation never certifies ownership transfer or reader restart.
struct PreparedTerminalInput {
    handle: TerminalHandle,
    token: Arc<AtomicBool>,
    resumed: crossbeam_channel::Receiver<Result<(), String>>,
}

impl PreparedTerminalInput {
    fn prepare(handle: TerminalHandle) -> Result<Self, crate::terminal::InputHandoffRefusal> {
        let token = Arc::new(AtomicBool::new(true));
        let (reply, resumed) = crossbeam_channel::bounded(1);
        // Own rollback before sending: timeout or any later save/refusal must
        // cancel this exact token, never a subsequent preparation.
        let cut = Self {
            handle,
            token,
            resumed,
        };
        cut.handle.prepare_input_handoff(cut.token.clone(), reply)?;
        Ok(cut)
    }
}

impl Drop for PreparedTerminalInput {
    fn drop(&mut self) {
        self.handle.cancel_input_handoff(&self.token);
        match self.resumed.recv_timeout(Duration::from_secs(3)) {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                tracing::error!(%error, "terminal input rollback remains unconfirmed; original owner stays fenced")
            }
            Err(error) => {
                tracing::error!(%error, "terminal input cut outcome remains unconfirmed; original owner stays fenced")
            }
        }
    }
}

impl HostState {
    /// Whether this conversation is available for work, including one that
    /// will reopen its provider when the next work arrives.
    pub(super) fn chat_availability(&self, id: TerminalId) -> super::chat::Availability {
        use super::chat::Availability;
        self.chats.get(&id).map_or(Availability::Exited, |record| {
            Availability::of(&record.handle, self.retiring_providers.contains_key(&id))
        })
    }

    /// Publishes metadata from the chat `id`, just put in `chats`.
    pub(super) fn chat_added(&mut self, id: TerminalId) {
        self.stopped_automation_chats.remove(&id);
        if let (Some(work), Some(record)) = (&self.work, self.chats.get(&id)) {
            work.chat_added(id, record.session.launch.provider);
        }
        if let Some(titles) = &self.channel_titles {
            titles.offer(super::workspace::titles::Target::Chat(id));
        }
        if let Some(courier) = &self.mailbox {
            courier.wake();
        }
        if self
            .chats
            .get(&id)
            .is_some_and(super::chat::Record::unsubscribed_history)
        {
            self.recheck_history_readers();
        }
    }

    pub(super) fn mark_automation_chat_stopped(
        &mut self,
        id: TerminalId,
        instance: uuid::Uuid,
    ) -> Result<(), String> {
        if !self.chats.get(&id).is_some_and(|record| {
            record.execution_instance == instance && record.handle.is_completed()
        }) {
            return Err("The automation provider changed before its stop was recorded".into());
        }
        if self.stopped_automation_chats.insert(id, instance) != Some(instance) {
            self.inventory_changed();
        }
        Ok(())
    }

    pub(super) fn automation_chat_stopped(&self, record: &super::chat::Record) -> bool {
        self.stopped_automation_chats.get(&record.session.id) == Some(&record.execution_instance)
    }

    pub(super) fn recheck_history_readers(&self) {
        if let Some(worker) = &self.history_retirement {
            let _ = worker.try_send(());
        }
    }

    /// Clear the exact transition token and wake an orphan it could have
    /// deferred. A release's own refusal leaves the same reader eligible.
    pub(super) fn clear_chat_reservation(&mut self, source: &crate::chat::Session) -> bool {
        if self.chat_spawning.get(&source.id) != Some(source) {
            return false;
        }
        self.chat_spawning.remove(&source.id);
        if let Some(retirement) = self.retiring_providers.remove(&source.id) {
            retirement.finish();
            if let Some(courier) = &self.mailbox {
                courier.wake();
            }
        }
        if !self.chat_releases.remove(&source.id)
            && self
                .chats
                .get(&source.id)
                .is_some_and(super::chat::Record::unsubscribed_history)
        {
            self.recheck_history_readers();
        }
        true
    }

    pub(super) fn enable_holder_recovery(&mut self) {
        self.recover_holders = true;
    }
    pub(crate) fn new(proof: HostSessionProof) -> Self {
        Self {
            recover_holders: false,
            recovery_socket: None,
            #[cfg(test)]
            terminal_recovery_proc_root: None,
            account_lifecycle: Default::default(),
            worktree_removals: Default::default(),
            proof: Arc::new(proof),
            device_id: None,
            codex_listeners: super::chat::CodexListenerRoots::at(std::env::temp_dir()),
            terminals: BTreeMap::new(),
            terminal_completions: retention::Completions::default(),
            terminal_retirements: BTreeMap::new(),
            spawning: BTreeSet::new(),
            spawning_transcripts: BTreeMap::new(),
            spawning_terminals: BTreeMap::new(),
            retained_terminal_closes: BTreeMap::new(),
            handoff_terminals: BTreeMap::new(),
            startup_custody: BTreeSet::new(),
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            publishing_startup: false,
            #[cfg(target_os = "macos")]
            parked_update: None,
            publication_pending: BTreeMap::new(),
            paused_update_terminals: BTreeSet::new(),
            startup_recovery: None,
            retained_startup_checkpoint: None,
            recovery_independence: Default::default(),
            #[cfg(test)]
            test_fail_startup_commit: None,
            #[cfg(test)]
            test_checkpoint_failure_at: None,
            browser_logins_spawning: BTreeSet::new(),
            clients: BTreeMap::new(),
            watchers: BTreeSet::new(),
            model: None,
            #[cfg(target_os = "linux")]
            workspace_reopening: false,
            #[cfg(target_os = "linux")]
            workspace_deferred_terminals: BTreeMap::new(),
            #[cfg(target_os = "linux")]
            workspace_deferred_native: BTreeMap::new(),
            #[cfg(target_os = "linux")]
            workspace_deferred_interaction: BTreeMap::new(),
            workspace_registry: None,
            channel_titles: None,
            execution_registry: None,
            agent_clients: BTreeMap::new(),
            agent_client_authorities: BTreeMap::new(),
            browser_cdp: None,
            peers: Default::default(),
            automations: None,
            prompt_answering: None,
            schedules: None,
            schedules_failed: None,
            work: None,
            candidates: None,
            rollouts: Arc::default(),
            device_stats: Default::default(),
            mailbox: None,
            mailbox_seal: None,
            delivered_frames: None,
            mail_posted: Arc::default(),
            execution: execution::ExecutionCoordination::default(),
            idle_adoptions: BTreeMap::new(),
            chat_work_instances: BTreeMap::new(),
            stopped_automation_chats: BTreeMap::new(),
            retiring_providers: BTreeMap::new(),
            terminal_hooks: BTreeMap::new(),
            execution_startups: BTreeMap::new(),
            model_watchers: BTreeSet::new(),
            #[cfg(target_os = "linux")]
            reopening_model_watchers: BTreeMap::new(),
            client_peers: BTreeMap::new(),
            notifications: None,
            mobile_relay: None,
            notification_closed: BTreeSet::new(),
            notification_watchers: BTreeMap::new(),
            mobile_watchers: BTreeMap::new(),
            mobile_bridges: BTreeMap::new(),
            phone_watch: Arc::default(),
            notification_activation: BTreeMap::new(),
            subscriptions: Subscriptions::default(),
            last_viewport_epoch: 0,
            shutting_down: false,
            shutdown_requested: false,
            shutdown_signal: tokio::sync::watch::Sender::new(()),
            ordinary_exit_control_pending: false,
            ordinary_exit_cleanup_pending: false,
            ordinary_exit_cleanup_failure: None,
            ordinary_exit_cleanup_retry: false,
            ordinary_exit_registration_closed: false,
            custody_replies: BTreeSet::new(),
            inventory_generation: 0,
            terminal_list_cursors: BTreeMap::new(),
            tally_updates: Arc::new(tokio::sync::Notify::new()),
            published_terminal_workers: Default::default(),
            shutdown_capabilities: VecDeque::new(),
            native_chat_capacity: crate::native_chat_capacity::DEFAULT_LIMIT as usize,
            prompt_cache: Arc::new(super::agent_execution::prompt_cache::Calibration::in_memory()),
            chat_deliveries: None,
            chats: BTreeMap::new(),
            held_followups: BTreeMap::new(),
            background_chat_closes: None,
            chat_handoffs: BTreeMap::new(),
            direct_chat_resumes: BTreeMap::new(),
            chat_spawning: BTreeMap::new(),
            transcript_handoffs: 0,
            chat_releases: BTreeSet::new(),
            chat_close_reservations: BTreeMap::new(),
            pane_chat_starts: BTreeMap::new(),
            historical_chat_retirements: BTreeMap::new(),
            chat_bindings: BTreeMap::new(),
            native_closing: BTreeMap::new(),
            native_actor_outcomes: None,
            native_execution_observations: Default::default(),
            native_actor_startups: BTreeMap::new(),
            native_adoption_failures: Default::default(),
            agent_observer: Arc::new(crate::agent::observe::Observer::new()),
            agent_activity_wake: Arc::new(super::activity::Wake::default()),
            agent_probes: Arc::default(),
            control_gate: Arc::default(),
            upgrade: None,
            upgrade_chats: BTreeMap::new(),
            chat_resolutions: BTreeMap::new(),
            history_retirement: None,
            exited_queue_transfers: Default::default(),
            chat_inventory_transfers: Default::default(),
            exited_queue_archive: Arc::default(),
            upgrade_evidence: None,
        }
    }

    pub(crate) fn proof(&self) -> &HostSessionProof {
        &self.proof
    }

    pub(super) fn has_committed_upgrade(&self) -> bool {
        self.upgrade.is_some()
    }

    /// The shared proof, for a broadcast that must not clone it per subscriber.
    pub(crate) fn proof_handle(&self) -> Arc<HostSessionProof> {
        Arc::clone(&self.proof)
    }

    pub(crate) fn register_client(&mut self, client_id: ClientId) -> Arc<DeliveryQueue> {
        let delivery = Arc::new(DeliveryQueue::new(client_id, DEFAULT_CLIENT_QUEUE_CAPACITY));
        if self.ordinary_exit_registration_closed {
            // The existing writer closes both stream directions when this
            // already-closed queue drains; its reader cannot hang final join.
            delivery.close_after_drain();
            return delivery;
        }
        self.clients.insert(client_id, Arc::clone(&delivery));
        delivery
    }

    pub(super) fn record_client_peer(
        &mut self,
        client: ClientId,
        pid: Option<u32>,
        requires_session_authority: bool,
        presenter: Option<std::sync::Arc<crate::agent_execution::Presenter>>,
    ) {
        if self.clients.contains_key(&client) {
            self.client_peers.insert(
                client,
                ClientPeer {
                    pid,
                    requires_session_authority,
                    presenter,
                },
            );
        }
    }

    /// What the daemon saw of `client`'s process inside a terminal, which
    /// its requests' authorities carry.
    pub(super) fn client_presenter(
        &self,
        client: ClientId,
    ) -> Option<std::sync::Arc<crate::agent_execution::Presenter>> {
        self.client_peers
            .get(&client)
            .and_then(|peer| peer.presenter.clone())
    }

    /// The shell the person opened and types `client`'s commands in, when
    /// they do.
    pub(super) fn client_person_shell(&self, client: ClientId) -> Option<TerminalId> {
        self.client_peers
            .get(&client)
            .and_then(|peer| peer.presenter.as_ref())
            .filter(|presenter| presenter.person)
            .map(|presenter| presenter.terminal)
    }

    /// The process that opened `client`'s connection, when the kernel said.
    pub(super) fn client_peer_pid(&self, client: ClientId) -> Option<u32> {
        self.client_peers.get(&client).and_then(|peer| peer.pid)
    }

    pub(super) fn client_requires_session_authority(&self, client: ClientId) -> bool {
        self.client_peers
            .get(&client)
            .is_some_and(|peer| peer.requires_session_authority)
    }

    /// Subscribes `client_id` to terminal-inventory edges. Repeating it is
    /// harmless, so a reconnecting observer never has to track whether its
    /// previous subscription survived.
    pub(crate) fn watch_terminals(&mut self, client_id: ClientId) {
        self.watchers.insert(client_id);
    }

    /// Drops a departing client's delivery identity without unregistering its
    /// subscriptions, which is all a committed shutdown may still do.
    pub(crate) fn forget_client_delivery(&mut self, client_id: ClientId) {
        self.terminal_list_cursors.remove(&client_id);
        self.forget_mobile_client(client_id);
        self.chat_resolutions.remove(&client_id);
        self.exited_queue_transfers.remove(client_id);
        self.chat_inventory_transfers.remove(client_id);
        if self.notification_watchers.remove(&client_id).is_some()
            && let Some(notifications) = &self.notifications
        {
            notifications.presence(client_id, None);
        }
        self.clients.remove(&client_id);
        self.client_peers.remove(&client_id);
        self.watchers.remove(&client_id);
        self.model_watchers.remove(&client_id);
        #[cfg(target_os = "linux")]
        self.forget_reopening_model(client_id);
        self.agent_clients.remove(&client_id);
        self.agent_client_authorities.remove(&client_id);
        self.peers.disconnect(client_id);
    }

    /// Installs the durable shared sidebar model.
    ///
    /// The daemon's entry point opens the store, not [`HostState::new`]: a host
    /// constructed for a test must not reach into the user's data directory, and
    /// a daemon that cannot open the store still has terminals to host.
    #[cfg(test)]
    pub(crate) fn install_model(&mut self, registry: super::model::Registry) -> bool {
        self.install_workspace(WorkspaceConnections::open(registry))
    }

    pub(super) fn install_workspace(&mut self, mut workspace: WorkspaceConnections) -> bool {
        let durable = workspace.durable();
        // Waiters for mail, such as a linked computer's relay, watch the
        // host's own signal, which every store opened since then shares.
        workspace.model.share_mail_posted(self.mail_posted.clone());
        for writer in [&workspace.workspace, &workspace.execution]
            .into_iter()
            .flatten()
        {
            writer
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .share_mail_posted(self.mail_posted.clone());
        }
        self.mail_posted.notify();
        self.model = Some(workspace.model);
        self.workspace_registry = workspace.workspace;
        self.execution_registry = workspace.execution;
        self.mailbox_seal = workspace.mailbox_seal;
        self.delivered_frames = workspace.delivered_frames;
        #[cfg(target_os = "linux")]
        for (&client, &watch) in &self.reopening_model_watchers {
            if watch != ReopeningModelWatch::Offered
                && let Some(delivery) = self.clients.get(&client)
            {
                delivery.close_after_drain();
            }
        }
        durable
    }

    pub(super) fn model_path(&self) -> Option<&std::path::Path> {
        self.model.as_ref().map(super::model::Registry::path)
    }

    /// How many hosted agents are working, and how many are waiting on the
    /// user, across running terminals and native conversations.
    pub(super) fn agent_tally(&self) -> crate::tray::AgentTally {
        use crate::agent::ActivityState;
        let terminals = self
            .terminals
            .values()
            .filter(|record| record.running)
            .filter_map(|record| record.handle.agent_activity())
            .map(|activity| activity.state);
        let chats = self.chats.values().map(|record| record.handle.activity());
        terminals
            .chain(chats)
            .fold(crate::tray::AgentTally::default(), |mut tally, state| {
                match state {
                    ActivityState::Working => tally.working += 1,
                    ActivityState::Waiting
                    | ActivityState::Approval
                    | ActivityState::Question
                    | ActivityState::Plan => {
                        tally.waiting += 1;
                    }
                    ActivityState::Idle | ActivityState::Unknown => {}
                }
                tally
            })
    }

    pub(super) fn inventory_changed(&mut self) {
        self.inventory_generation += 1;
        self.tally_updates.notify_one();
        self.mobile_sessions_changed();
    }

    pub(super) fn notification_snapshot(&self) -> crate::notifications::Snapshot {
        self.notifications.as_ref().map_or_else(
            || crate::notifications::Snapshot {
                diagnostic: Some("The daemon notification service is unavailable".into()),
                ..Default::default()
            },
            super::notifications::Handle::snapshot,
        )
    }

    pub(super) fn watch_notifications(
        &mut self,
        client: ClientId,
        presence: crate::notifications::Presence,
    ) -> Option<crate::notifications::Target> {
        let activation = self.notification_activation.remove(&presence.destination());
        if let Some(notifications) = &self.notifications {
            notifications.presence(client, Some(presence.clone()));
        }
        if let Some(previous) = self.notification_watchers.insert(client, presence) {
            self.recheck_dropped_window_history(&previous);
        }
        activation
    }

    pub(super) fn command_window_open(&self) -> bool {
        self.notification_watchers
            .values()
            .any(|presence| presence.application == crate::notifications::Application::Cagents)
    }

    pub(super) fn window_claims_session(&self, session: TerminalId) -> bool {
        self.notification_watchers
            .values()
            .any(|presence| presence.sessions.contains(&session))
    }

    fn recheck_dropped_window_history(&self, previous: &crate::notifications::Presence) {
        if previous.sessions.iter().any(|id| {
            self.chats
                .get(id)
                .is_some_and(super::chat::Record::unsubscribed_history)
                && !self.window_claims_session(*id)
        }) {
            self.recheck_history_readers();
        }
    }

    /// Partition a window publication into new and existing live claims.
    pub(super) fn partition_notification_sessions(
        &self,
        presence: &crate::notifications::Presence,
    ) -> (Vec<TerminalId>, Vec<TerminalId>) {
        if presence.sessions.is_empty() {
            return (Vec::new(), Vec::new());
        }
        let claimed: HashSet<_> = self
            .notification_watchers
            .values()
            .filter(|current| {
                current.application == presence.application && current.window == presence.window
            })
            .flat_map(|current| current.sessions.iter().copied())
            .collect();
        let mut seen = HashSet::with_capacity(presence.sessions.len());
        presence
            .sessions
            .iter()
            .copied()
            .filter(|session| seen.insert(*session))
            .partition(|session| !claimed.contains(session))
    }

    pub(super) fn notification_presence(&mut self, presence: crate::notifications::Presence) {
        let mut dropped_history = false;
        for (&client, current) in &mut self.notification_watchers {
            if current.destination() == presence.destination() {
                dropped_history |= current.sessions.iter().any(|id| {
                    !presence.sessions.contains(id)
                        && self
                            .chats
                            .get(id)
                            .is_some_and(super::chat::Record::unsubscribed_history)
                });
                *current = presence.clone();
                if let Some(notifications) = &self.notifications {
                    notifications.presence(client, Some(presence.clone()));
                }
            }
        }
        if dropped_history {
            self.recheck_history_readers();
        }
    }

    /// Tells every window watching notifications that `repository`'s pending
    /// automation requests changed, so one offering them reads them again.
    pub(in crate::host) fn automation_proposals_changed(&self, repository: &std::path::Path) {
        self.notify_window_watchers(ServerMessage::AutomationProposalsChanged {
            repository: repository.to_path_buf(),
        });
    }

    pub(super) fn notify_window_watchers(&self, message: ServerMessage) {
        for client in self.notification_watchers.keys() {
            if let Some(delivery) = self.clients.get(client) {
                let _ = delivery.push(ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: None,
                    proof: self.proof().clone(),
                    message: message.clone(),
                });
            }
        }
    }

    pub(super) fn watch_mobile(
        &mut self,
        client: ClientId,
        topic: MobileWatch,
    ) -> Result<(), ProtocolError> {
        if let MobileWatch::Conversation(chat) = topic
            && self.chats.get(&chat).is_none_or(|record| {
                !record.subscribers.contains_key(&client)
                    || (record.handle.is_completed()
                        && !record.handle.owns_work()
                        && !record.returning_terminal)
            })
        {
            return Err(not_found(chat));
        }
        self.mobile_watchers.insert(
            client,
            MobileSubscription {
                topic,
                pending: Cell::new(false),
            },
        );
        Ok(())
    }

    /// Rearm before taking the snapshot. A change racing that read is either
    /// visible in its result or advances the next snapshot.
    pub(super) fn mobile_snapshot_started(&self, client: ClientId, topic: MobileWatch) {
        if let Some(watch) = self.mobile_watchers.get(&client)
            && watch.topic == topic
        {
            watch.pending.set(false);
        }
    }

    fn mobile_changed(&self, topic: MobileWatch) {
        for (&client, watch) in &self.mobile_watchers {
            if watch.topic == topic
                && !watch.pending.replace(true)
                && let Some(delivery) = self.clients.get(&client)
            {
                let _ = delivery.push(Outbound::broadcast(
                    &self.proof,
                    ServerMessage::MobileChanged { topic },
                ));
            }
        }
    }

    pub(super) fn register_mobile_bridge(
        &mut self,
        client: ClientId,
        endpoints: MobileBridgeEndpoints,
    ) {
        if self.mobile_bridges.insert(client, endpoints).is_none() {
            self.mobile_changed(MobileWatch::BridgePresence);
        }
    }

    pub(super) fn mobile_bridges(
        &self,
        client: ClientId,
        include_endpoints: bool,
    ) -> (usize, Vec<MobileBridgeEndpoints>) {
        self.mobile_snapshot_started(client, MobileWatch::BridgePresence);
        let endpoints = if include_endpoints {
            self.mobile_bridges.values().copied().collect()
        } else {
            Vec::new()
        };
        (self.mobile_bridges.len(), endpoints)
    }

    fn forget_mobile_client(&mut self, client: ClientId) {
        self.mobile_watchers.remove(&client);
        self.phone_watch.forget(client);
        if self.mobile_bridges.remove(&client).is_some() {
            self.mobile_changed(MobileWatch::BridgePresence);
        }
    }

    pub(super) fn mobile_sessions_changed(&self) {
        self.mobile_changed(MobileWatch::Sessions);
    }

    pub(super) fn mobile_chat_ended(&mut self, id: TerminalId) {
        self.mobile_sessions_changed();
        let topic = MobileWatch::Conversation(id);
        self.mobile_changed(topic);
        self.mobile_watchers.retain(|_, watch| watch.topic != topic);
    }

    pub(super) fn remove_chat(&mut self, id: TerminalId) -> Option<super::chat::Record> {
        let record = self.chats.remove(&id)?;
        self.chat_work_instances.remove(&id);
        self.execution.remove_console_run_read(id);
        self.stopped_automation_chats.remove(&id);
        self.direct_chat_resumes.remove(&id);
        self.exited_queue_archive
            .forget_resident(record.execution_instance);
        self.mobile_chat_ended(id);
        // Its lineage may have no live conversation left for its messages.
        if let Some(courier) = &self.mailbox {
            courier.wake();
        }
        Some(record)
    }

    pub(super) fn notifications_changed(&self) {
        self.mobile_changed(MobileWatch::Notifications);
        for client in self.notification_watchers.keys() {
            if let Some(delivery) = self.clients.get(client) {
                let _ = delivery.push(ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: None,
                    proof: self.proof().clone(),
                    message: ServerMessage::NotificationsChanged,
                });
            }
        }
    }

    #[cfg(test)]
    pub(super) fn activate_notification(
        &mut self,
        target: crate::notifications::Target,
        source_session: Option<TerminalId>,
        remembered_window: Option<&str>,
    ) -> String {
        self.activate_notification_destination(target, source_session, remembered_window, None)
            .window
    }

    pub(super) fn activate_notification_destination(
        &mut self,
        target: crate::notifications::Target,
        source_session: Option<TerminalId>,
        remembered_window: Option<&str>,
        preferred: Option<&crate::notifications::Destination>,
    ) -> crate::notifications::Destination {
        use crate::notifications::{Application, Destination};
        let owner = self
            .notification_watchers
            .iter()
            .filter(|(_, presence)| {
                source_session.is_some_and(|session| presence.sessions.contains(&session))
                    || (matches!(
                        target,
                        crate::notifications::Target::AgentRun(_)
                            | crate::notifications::Target::Automation { .. }
                    ) && presence.application == Application::Cagents)
                    || preferred.is_some_and(|destination| *destination == presence.destination())
            })
            .max_by_key(|(_, presence)| {
                (
                    source_session.is_some_and(|session| presence.focused == Some(session)),
                    Some(presence.window.as_str()) == remembered_window,
                    source_session.is_some_and(|session| presence.sessions.contains(&session)),
                    presence.window == crate::instance::PRIMARY_WINDOW,
                )
            });
        if let Some((&client, presence)) = owner {
            let destination = presence.destination();
            if let Some(delivery) = self.clients.get(&client) {
                let _ = delivery.push(ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: None,
                    proof: self.proof().clone(),
                    message: ServerMessage::NotificationActivated { target },
                });
            }
            return destination;
        }
        let destination = preferred.cloned().unwrap_or_else(|| Destination {
            application: Application::Cagents,
            window: remembered_window
                .unwrap_or(crate::instance::PRIMARY_WINDOW)
                .to_owned(),
        });
        if self.notification_activation.len() < 32
            || self.notification_activation.contains_key(&destination)
        {
            self.notification_activation
                .insert(destination.clone(), target);
        }
        destination
    }

    pub(super) fn subscribe_model(&mut self, client_id: ClientId) {
        self.model_watchers.insert(client_id);
    }

    #[cfg(target_os = "linux")]
    pub(super) fn subscribe_reopening_model(&mut self, client_id: ClientId) -> bool {
        let watch = self
            .reopening_model_watchers
            .entry(client_id)
            .or_insert(ReopeningModelWatch::Offered);
        if *watch == ReopeningModelWatch::Offered {
            return false;
        }
        *watch = ReopeningModelWatch::Observing;
        true
    }

    #[cfg(target_os = "linux")]
    pub(super) fn accept_reopening_model(&mut self, client_id: ClientId) -> bool {
        let Some(watch) = self.reopening_model_watchers.get_mut(&client_id) else {
            return false;
        };
        if *watch == ReopeningModelWatch::Offered {
            *watch = ReopeningModelWatch::Accepted;
        }
        true
    }

    #[cfg(target_os = "linux")]
    pub(super) fn reopening_model_accepted(&self, client_id: ClientId) -> bool {
        matches!(
            self.reopening_model_watchers.get(&client_id),
            Some(ReopeningModelWatch::Accepted | ReopeningModelWatch::Observing)
        )
    }

    #[cfg(target_os = "linux")]
    pub(super) fn observing_reopening_model(&self, client_id: ClientId) -> bool {
        self.reopening_model_watchers.get(&client_id) == Some(&ReopeningModelWatch::Observing)
    }

    #[cfg(target_os = "linux")]
    pub(super) fn forget_reopening_model(&mut self, client_id: ClientId) {
        self.reopening_model_watchers.remove(&client_id);
    }

    /// Subscribes `client_id` to shared-model edges and returns the model.
    ///
    /// Both happen under one lock, so an edit applied between subscribing and
    /// reading cannot fall into a gap: a client either sees it in the model it
    /// is handed or receives it as an edge afterwards, never neither.
    #[cfg(test)]
    pub(crate) fn watch_model(
        &mut self,
        client_id: ClientId,
    ) -> Result<WorkspaceModel, ProtocolError> {
        let model = self.registry()?.model().map_err(model_unavailable)?;
        self.model_watchers.insert(client_id);
        Ok(model)
    }

    #[cfg(test)]
    pub(crate) fn read_model(&self) -> Result<WorkspaceModel, ProtocolError> {
        self.model
            .as_ref()
            .ok_or_else(missing_registry)?
            .model()
            .map_err(model_unavailable)
    }

    /// Applies one edit and tells every other watcher about it.
    #[cfg(test)]
    pub(crate) fn edit_model(
        &mut self,
        origin: ClientId,
        edit: ModelEdit,
    ) -> Result<WorkspaceModel, ProtocolError> {
        self.edit_model_delta(origin, edit)?;
        self.registry()?.model().map_err(model_unavailable)
    }

    #[cfg(test)]
    pub(crate) fn edit_model_delta(
        &mut self,
        origin: ClientId,
        edit: ModelEdit,
    ) -> Result<crate::workspace_model::delta::EditReceipt, ProtocolError> {
        self.ensure_view_retention_available(&edit)?;
        let edit = edit
            .canonicalized()
            .map_err(|error| ProtocolError::new(ProtocolErrorCode::InvalidRequest, error, false))?;
        if let ModelEdit::SuggestConversationTitle {
            id,
            card,
            expected_revision,
            title,
            source,
        } = &edit
        {
            let expected = self
                .registry()?
                .title_conversation(*id, *card, *expected_revision)
                .map_err(model_unavailable)?;
            self.validate_title_conversation(expected, title, *source)?;
        }
        if matches!(
            &edit,
            ModelEdit::ChangeView {
                change: crate::workspace_model::views::Change::RemoveSource { .. },
                ..
            }
        ) {
            let ModelEdit::ChangeView { operation, .. } = &edit else {
                unreachable!()
            };
            if !self
                .registry()?
                .view_operation_seen(*operation)
                .map_err(model_unavailable)?
            {
                self.validate_view_removal(&edit).map_err(|reason| {
                    ProtocolError::new(ProtocolErrorCode::InvalidRequest, reason.to_string(), false)
                })?;
            }
        }
        let applied = super::workspace::apply_delta(self.registry()?, &edit)?;
        if applied.changed {
            self.announce_model_edit(
                origin,
                applied.receipt.sequence,
                &edit,
                &applied.receipt.effects,
            );
        }
        Ok(applied.receipt)
    }

    /// Checks the resident chat metadata that authorizes an inferred title.
    /// Returns whether the provider explicitly removed its own title, allowing
    /// the canonical fallback to replace that source.
    ///
    /// The workspace writer calls this while it holds SQL writer admission,
    /// after it acquired that admission off the host lock. Keep it free of
    /// registry access: an SQLite wait while HostState is held would stall
    /// terminal delivery and every other daemon request.
    pub(super) fn validate_title_conversation(
        &self,
        expected: crate::chat::Session,
        title: &str,
        source: crate::model::ChannelTitleSource,
    ) -> Result<bool, ProtocolError> {
        let naming = self.title_conversation(&expected)?;
        let cleared = naming.provider_cleared && source == crate::model::ChannelTitleSource::Prompt;
        match naming.title() {
            Some((current, kind)) if current == title && kind == source => Ok(cleared),
            // Older retained helpers and window transcript readers may know an
            // opening the resident hasn't read. A real opening supersedes the
            // provisional title of a conversation without a meaningful prompt yet.
            Some((_, crate::model::ChannelTitleSource::Prompt))
                if source == crate::model::ChannelTitleSource::Prompt
                    && naming
                        .opening
                        .as_ref()
                        .is_some_and(crate::chat::OpeningTitle::provisional) =>
            {
                Ok(false)
            }
            None if source == crate::model::ChannelTitleSource::Prompt => {
                Ok(cleared && title.is_empty())
            }
            _ => Err(Self::stale_title()),
        }
    }

    fn stale_title() -> ProtocolError {
        ProtocolError::new(
            ProtocolErrorCode::InvalidRequest,
            "The conversation's current name or source changed; refresh before suggesting a title",
            false,
        )
    }

    pub(super) fn title_conversation(
        &self,
        expected: &crate::chat::Session,
    ) -> Result<crate::chat::runtime::ConversationNaming, ProtocolError> {
        let actual = self.chats.get(&expected.id).ok_or_else(Self::stale_title)?;
        if expected.proof.as_ref() != Some(self.proof())
            || actual.session.launch.provider != expected.launch.provider
            || actual.session.launch.recipe != expected.launch.recipe
        {
            return Err(Self::stale_title());
        }
        // The request holds workspace writer admission and keeps this
        // resident identity guard through its SQLite commit. Read only current
        // metadata, not Store, history or files; no later workspace edit can
        // overtake the validated commit.
        let naming = actual.handle.conversation_naming().map_err(|reason| {
            let busy = reason == crate::chat::runtime::TitleUnavailable::Busy;
            ProtocolError::new(
                if busy {
                    ProtocolErrorCode::QueueFull
                } else {
                    ProtocolErrorCode::Internal
                },
                if busy {
                    "Conversation metadata is busy; retry the original title suggestion"
                } else {
                    "Conversation metadata is unavailable"
                },
                busy,
            )
        })?;
        // A pane that has not recorded its conversation is identified by its
        // resident chat, as the view writer identifies it, whether or not the
        // provider has reported the conversation yet: Claude reports it only
        // after it reads the first prompt, and a chat shown in no window reads
        // no snapshot, so its pane learns the conversation only when someone
        // opens it. A pane that recorded one names only that conversation.
        if let Some(recorded) = &expected.launch.session_id
            && naming.session.as_ref() != Some(recorded)
        {
            return Err(Self::stale_title());
        }
        Ok(naming)
    }

    #[cfg(test)]
    fn registry(&mut self) -> Result<&mut super::model::Registry, ProtocolError> {
        self.model.as_mut().ok_or_else(missing_registry)
    }

    /// Tells every model watcher except `origin` about an applied edit.
    ///
    /// The edges go through the per-client delivery queue rather than a redraw
    /// broadcast, because a redraw broadcast returns early for a subscriber that
    /// is not visible and a sidebar edge is not a repaint - a hidden window that
    /// missed one would show a channel that no longer exists until it restarted.
    pub(super) fn announce_model_edit(
        &self,
        origin: ClientId,
        sequence: u64,
        edit: &ModelEdit,
        effects: &crate::workspace_model::delta::EditEffects,
    ) {
        self.mobile_sessions_changed();
        if !effects.views.is_empty()
            || !effects.agents.is_empty()
            || !effects.removed_agents.is_empty()
        {
            self.recheck_history_readers();
        }
        // A pane opened, closed or handed over, or a session ended: who may
        // drive which browser pane is read again, off this lock.
        if let Some(bridge) = &self.browser_cdp
            && (effects.browser_agents.is_some()
                || !effects.views.is_empty()
                || !effects.agents.is_empty()
                || !effects.removed_agents.is_empty())
        {
            bridge.owners_changed();
        }
        if let Some(work) = &self.work
            && !(effects.projects.is_empty() && effects.removed_projects.is_empty())
        {
            work.projects_changed();
        }
        let edit = edit.committed();
        let deliveries = self
            .model_watchers
            .iter()
            .filter(|&&client| client != origin)
            .filter_map(|client| self.clients.get(client).map(Arc::as_ref));
        publish(&self.proof, deliveries, || {
            ServerMessage::WorkspaceModelEdited {
                sequence,
                edit: edit.as_ref().clone(),
                effects: effects.clone(),
            }
        });
        if let Some(titles) = &self.channel_titles {
            for view in &effects.views {
                if let crate::workspace_model::views::Scope::Channel(id) = view.scope
                    && view.after.is_some()
                {
                    titles.offer(super::workspace::titles::Target::Channel(id));
                }
            }
            // Clearing a name may reveal the automatic title, which the
            // titler stops refreshing while a name shows.
            if let ModelEdit::RetitleChannel { id, title }
            | ModelEdit::AgentRetitleChannel { id, title } = edit.as_ref()
                && title.is_empty()
            {
                titles.offer(super::workspace::titles::Target::Channel(*id));
            }
        }
    }

    /// Tells every observing client except `creator` that a terminal now
    /// exists.
    ///
    /// The creator is excluded because it already holds the descriptor its own
    /// `Spawn` returned; announcing it back would ask every spawning client to
    /// recognise and discard its own work. One descriptor serves the whole
    /// fan-out: a recipient cannot be attached to a terminal that was created
    /// by someone else a moment ago.
    pub(super) fn announce_created(host: &SharedHost, creator: ClientId, terminal_id: TerminalId) {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        if state.watchers.iter().all(|&watcher| watcher == creator) {
            return;
        }
        let Some((state, transcript)) = resolve_current_transcript(host, state, terminal_id) else {
            return;
        };
        let Ok(mut terminal) = state.descriptor_as(false, terminal_id) else {
            return;
        };
        terminal.transcript = transcript;
        for client_id in &state.watchers {
            if *client_id == creator {
                continue;
            }
            if let Some(delivery) = state.clients.get(client_id) {
                let _ = delivery.push(Outbound::broadcast(
                    &state.proof,
                    ServerMessage::TerminalCreated {
                        terminal: terminal.clone(),
                    },
                ));
            }
        }
    }

    pub(crate) fn unregister_client(&mut self, client_id: ClientId) -> Vec<TerminalHandle> {
        self.terminal_list_cursors.remove(&client_id);
        self.forget_mobile_client(client_id);
        let mut recheck_history = self
            .chat_resolutions
            .remove(&client_id)
            .is_some_and(|attempt| attempt.is_history());
        self.exited_queue_transfers.remove(client_id);
        self.chat_inventory_transfers.remove(client_id);
        if let Some(presence) = self.notification_watchers.remove(&client_id) {
            self.recheck_dropped_window_history(&presence);
            if let Some(notifications) = &self.notifications {
                notifications.presence(client_id, None);
            }
        }
        for receipt in self.chat_handoffs.values_mut() {
            receipt.detach(client_id);
        }
        for record in self.chats.values_mut() {
            recheck_history |= record.detach(client_id);
        }
        if recheck_history {
            self.recheck_history_readers();
        }
        self.held_followups.retain(|_, holders| {
            holders.remove(&client_id);
            !holders.is_empty()
        });
        // With each terminal's visibility before the disconnect: only a change
        // is sent, as every other writer does. Re-sending Visible while
        // another client still shows the terminal would force a full capture.
        let terminals = self
            .subscriptions
            .by_client
            .get(&client_id)
            .map(|terminals| {
                terminals
                    .keys()
                    .map(|&terminal_id| {
                        (
                            terminal_id,
                            self.subscriptions.visibility(terminal_id),
                            self.subscriptions
                                .drives_presentation(client_id, terminal_id),
                        )
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let handles = terminals
            .iter()
            .filter_map(|(terminal_id, _, _)| {
                self.terminals
                    .get(terminal_id)
                    .map(|record| record.handle.clone())
            })
            .collect::<Vec<_>>();
        for (terminal_id, _, _) in &terminals {
            self.retain_presentation_watermark(client_id, *terminal_id);
        }
        self.subscriptions.disconnect(client_id);
        for (terminal_id, old_visibility, drove_presentation) in terminals {
            if drove_presentation {
                self.refresh_presentation_owner(terminal_id);
            }
            let new_visibility = self.subscriptions.visibility(terminal_id);
            if old_visibility != new_visibility
                && let Some(record) = self.terminals.get(&terminal_id)
            {
                record.handle.set_host_visibility(new_visibility);
            }
            self.disarm_output_if_observed(terminal_id);
        }
        if let Some(delivery) = self.clients.remove(&client_id) {
            delivery.close_after_drain();
        }
        self.client_peers.remove(&client_id);
        self.watchers.remove(&client_id);
        self.model_watchers.remove(&client_id);
        #[cfg(target_os = "linux")]
        self.forget_reopening_model(client_id);
        self.agent_clients.remove(&client_id);
        self.agent_client_authorities.remove(&client_id);
        self.peers.disconnect(client_id);
        handles
    }

    pub(crate) fn attach(
        &mut self,
        client_id: ClientId,
        terminal_id: TerminalId,
    ) -> Result<TerminalDescriptor, ProtocolError> {
        self.ensure_retention_available(&[terminal_id])?;
        let record = self
            .terminals
            .get(&terminal_id)
            .ok_or_else(|| not_found(terminal_id))?;
        if self.subscriptions.attached(client_id, terminal_id) {
            return self.descriptor(client_id, terminal_id);
        }
        let old_visibility = self.subscriptions.visibility(terminal_id);
        self.subscriptions
            .attach(client_id, terminal_id, TerminalVisibility::Hidden);
        let new_visibility = self.subscriptions.visibility(terminal_id);
        if old_visibility != new_visibility {
            record.handle.set_host_visibility(new_visibility);
        }
        self.rearm_output(client_id, terminal_id);
        self.descriptor(client_id, terminal_id)
    }

    pub(crate) fn detach(
        &mut self,
        client_id: ClientId,
        terminal_id: TerminalId,
    ) -> Result<(), ProtocolError> {
        if !self.terminals.contains_key(&terminal_id) {
            return Err(not_found(terminal_id));
        }
        if !self.subscriptions.attached(client_id, terminal_id) {
            return Ok(());
        }
        self.retain_presentation_watermark(client_id, terminal_id);
        let drove_presentation = self
            .subscriptions
            .drives_presentation(client_id, terminal_id);
        let old_visibility = self.subscriptions.visibility(terminal_id);
        self.subscriptions.detach(client_id, terminal_id);
        let new_visibility = self.subscriptions.visibility(terminal_id);
        if old_visibility != new_visibility {
            self.terminals[&terminal_id]
                .handle
                .set_host_visibility(new_visibility);
        }
        if drove_presentation {
            self.refresh_presentation_owner(terminal_id);
        }
        self.disarm_output_if_observed(terminal_id);
        Ok(())
    }

    pub(crate) fn set_visibility(
        &mut self,
        client_id: ClientId,
        terminal_id: TerminalId,
        requested: TerminalVisibility,
    ) -> Result<(), ProtocolError> {
        let record = self
            .terminals
            .get(&terminal_id)
            .ok_or_else(|| not_found(terminal_id))?;
        let Some(old_requested) = self
            .subscriptions
            .by_client
            .get(&client_id)
            .and_then(|terminals| terminals.get(&terminal_id))
            .copied()
        else {
            return Err(ProtocolError::new(
                ProtocolErrorCode::PermissionDenied,
                format!("client is not attached to terminal {terminal_id}"),
                false,
            ));
        };
        let drove_presentation = self
            .subscriptions
            .drives_presentation(client_id, terminal_id);
        let old_visibility = self.subscriptions.visibility(terminal_id);
        self.subscriptions
            .set_visibility(client_id, terminal_id, requested);
        let new_visibility = self.subscriptions.visibility(terminal_id);
        if old_visibility != new_visibility {
            record.handle.set_host_visibility(new_visibility);
        }
        if drove_presentation
            || self
                .subscriptions
                .drives_presentation(client_id, terminal_id)
        {
            self.refresh_presentation_owner(terminal_id);
        }
        if requested == TerminalVisibility::Visible {
            let generation = self.presentation_revision(client_id, terminal_id);
            if let Some(delivery) = self.clients.get(&client_id) {
                let _ = delivery.push(Outbound::broadcast(
                    &self.proof,
                    ServerMessage::Redraw {
                        terminal_id,
                        generation,
                    },
                ));
            }
        }
        if (old_requested == TerminalVisibility::Visible)
            != (requested == TerminalVisibility::Visible)
        {
            self.rearm_output(client_id, terminal_id);
        }
        Ok(())
    }

    fn rearm_output(&mut self, client_id: ClientId, terminal_id: TerminalId) {
        let Some(observation) = self.subscriptions.output.get_mut(&(client_id, terminal_id)) else {
            return;
        };
        observation.notified = false;
        if self
            .subscriptions
            .by_client
            .get(&client_id)
            .and_then(|terminals| terminals.get(&terminal_id))
            .is_some_and(|visibility| *visibility != TerminalVisibility::Visible)
            && let Some(record) = self.terminals.get(&terminal_id)
        {
            observation.after_sequence = record.handle.observe_next_output();
        }
        self.disarm_output_if_observed(terminal_id);
    }

    fn disarm_output_if_observed(&self, terminal_id: TerminalId) {
        let needs_output = self
            .subscriptions
            .by_terminal
            .get(&terminal_id)
            .is_some_and(|clients| {
                clients.iter().any(|(client, visibility)| {
                    *visibility != TerminalVisibility::Visible
                        && self
                            .subscriptions
                            .output
                            .get(&(*client, terminal_id))
                            .is_some_and(|observation| !observation.notified)
                })
            });
        if !needs_output && let Some(record) = self.terminals.get(&terminal_id) {
            record.handle.stop_observing_output();
        }
    }

    pub(crate) fn acknowledge_output(
        &mut self,
        client_id: ClientId,
        terminal_id: TerminalId,
        epoch: u64,
    ) -> Result<(), ProtocolError> {
        self.attached_terminal(client_id, terminal_id)?;
        let observation = self
            .subscriptions
            .output
            .get_mut(&(client_id, terminal_id))
            .expect("attached terminal observation");
        if epoch > observation.epoch {
            observation.epoch = epoch;
            self.rearm_output(client_id, terminal_id);
        }
        Ok(())
    }

    pub(super) fn attached_terminal_conversation(&self, client: ClientId, id: TerminalId) -> bool {
        self.attached_terminal(client, id).is_ok()
    }

    pub(crate) fn list(&self, client_id: ClientId) -> Vec<TerminalDescriptor> {
        self.list_descriptors(|id| self.descriptor(client_id, id))
    }

    pub(crate) fn list_with_lineage(&self, client_id: ClientId) -> Vec<TerminalDescriptor> {
        self.list_descriptors(|id| self.descriptor_with_lineage(client_id, id))
    }

    fn list_descriptors(
        &self,
        project: impl Fn(TerminalId) -> Result<TerminalDescriptor, ProtocolError>,
    ) -> Vec<TerminalDescriptor> {
        self.terminals
            .keys()
            .filter_map(|&terminal_id| project(terminal_id).ok())
            .collect()
    }

    /// Every terminal or conversation identity this daemon holds, is starting,
    /// adopting or still retiring, in identity order, and every transcript
    /// path those carry. A terminal is reserved in `spawning`, with its
    /// transcript, before its worker opens that file, so a transcript listed
    /// before this is read and named by none of these has no writer here.
    /// Erring towards inclusion only keeps a file one pass longer.
    /// The working directory session `id` was launched in, while the
    /// daemon hosts it.
    pub(super) fn session_working_directory(&self, id: TerminalId) -> Option<PathBuf> {
        self.terminals
            .get(&id)
            .map(|record| record.session.launch.working_directory.clone())
            .or_else(|| {
                self.chats
                    .get(&id)
                    .map(|record| record.session.launch.recipe.working_directory.clone())
            })
    }

    pub(crate) fn resident_terminals(&self) -> (Vec<TerminalId>, Vec<PathBuf>) {
        let mut resident: BTreeSet<TerminalId> = self.terminals.keys().copied().collect();
        resident.extend(self.spawning.iter().copied());
        resident.extend(self.startup_custody.iter().copied());
        resident.extend(self.terminal_retirements.keys().copied());
        resident.extend(self.publication_pending.keys().copied());
        resident.extend(self.chats.keys().copied());
        resident.extend(self.chat_spawning.keys().copied());
        resident.extend(self.chat_handoffs.keys().copied());
        resident.extend(self.chat_close_reservations.keys().copied());
        resident.extend(self.historical_chat_retirements.keys().copied());
        resident.extend(self.native_closing.keys().copied());
        resident.extend(self.native_actor_startups.keys().copied());

        let conversation_transcript = |session: &crate::chat::Session| {
            session
                .terminal
                .as_ref()
                .and_then(|terminal| terminal.transcript_path.clone())
        };
        let mut transcripts: BTreeSet<PathBuf> = self
            .terminals
            .values()
            .filter_map(|record| record.session.transcript_path.clone())
            .collect();
        transcripts.extend(self.spawning_transcripts.values().cloned());
        transcripts.extend(
            self.chats
                .values()
                .filter_map(|record| conversation_transcript(&record.session)),
        );
        transcripts.extend(
            self.chat_spawning
                .values()
                .filter_map(conversation_transcript),
        );
        transcripts.extend(
            self.chat_close_reservations
                .values()
                .flat_map(|removal| [&removal.source, &removal.current])
                .filter_map(conversation_transcript),
        );
        transcripts.extend(
            self.historical_chat_retirements
                .values()
                .filter_map(conversation_transcript),
        );
        transcripts.extend(
            self.chat_handoffs
                .values()
                .flat_map(super::chat::TerminalHandoff::transcript_paths)
                .cloned(),
        );
        (
            resident.into_iter().collect(),
            transcripts.into_iter().collect(),
        )
    }

    /// In-memory descriptor for ownership and continuity checks. Wire replies
    /// resolve transcript file metadata separately.
    pub(crate) fn descriptor(
        &self,
        client_id: ClientId,
        terminal_id: TerminalId,
    ) -> Result<TerminalDescriptor, ProtocolError> {
        self.descriptor_as(
            self.subscriptions.attached(client_id, terminal_id),
            terminal_id,
        )
    }

    pub(super) fn descriptor_with_lineage(
        &self,
        client_id: ClientId,
        terminal_id: TerminalId,
    ) -> Result<TerminalDescriptor, ProtocolError> {
        let mut descriptor = self.descriptor(client_id, terminal_id)?;
        let record = &self.terminals[&terminal_id];
        descriptor
            .upgrade_sources
            .clone_from(&record.upgrade_sources);
        descriptor
            .upgrade_relaunches
            .clone_from(&record.upgrade_relaunches);
        Ok(descriptor)
    }

    pub(super) fn terminal_lineage(
        &self,
        token: uuid::Uuid,
        source: &TerminalSession,
    ) -> Result<crate::terminal_ipc::TerminalLineageEvidence, ProtocolError> {
        use crate::terminal_ipc::TerminalLineageEvidence;
        let record = self
            .terminals
            .get(&source.id)
            .filter(|record| record.lineage.is_some_and(|lineage| lineage.token == token))
            .ok_or_else(|| {
                ProtocolError::new(
                    ProtocolErrorCode::NotAdmitted,
                    crate::terminal_ipc::TERMINAL_INVENTORY_CHANGED,
                    true,
                )
            })?;
        let best = |issued| TerminalLineageEvidence::source_match(source, issued);
        let matched = record
            .upgrade_sources
            .iter()
            .filter_map(|issued| best(issued).map(|rank| (rank, issued)))
            .max_by_key(|(rank, _)| *rank)
            .map(|(_, issued)| issued.clone());
        let relaunch = record
            .upgrade_relaunches
            .iter()
            .filter_map(|accepted| best(&accepted.source).map(|rank| (rank, accepted)))
            .filter(|(_, accepted)| accepted.recipe == record.session.launch)
            .max_by_key(|(rank, _)| *rank)
            .map(|(_, accepted)| accepted.clone());
        Ok(TerminalLineageEvidence {
            source: matched,
            relaunch,
        })
    }

    /// Typed recovery projects this already authenticated paired worker before
    /// installing the native-console association. Subscription state does not
    /// grant or remove the worker's current daemon ownership.
    pub(super) fn native_terminal_projection(
        &self,
        id: TerminalId,
    ) -> Result<TerminalSession, String> {
        let terminal = self
            .terminals
            .get(&id)
            .ok_or("The native console worker is unavailable")?;
        if terminal.handle.is_completed() || !self.proof().is_complete() {
            return Err(
                "The native console worker completed or its current ownership is unavailable"
                    .into(),
            );
        }
        let proof = self.proof();
        let mut current = terminal.session.clone();
        current.continuity = TerminalContinuity::Live {
            host_session_id: proof.host_session_id.clone(),
            boot_id: proof.boot_id.clone(),
            host_incarnation: proof.host_incarnation.clone(),
        };
        Ok(current)
    }

    pub(super) fn terminal_options(&self, id: TerminalId) -> Option<TerminalSpawnOptions> {
        self.terminals.get(&id).map(|record| record.options.clone())
    }

    /// The descriptor an observer with attachment state `attached` is owed.
    ///
    /// Attachment is the only per-client input, so a broadcast to observers
    /// that are all unattached by construction can build one descriptor
    /// instead of one per recipient.
    fn descriptor_as(
        &self,
        attached: bool,
        terminal_id: TerminalId,
    ) -> Result<TerminalDescriptor, ProtocolError> {
        let record = self
            .terminals
            .get(&terminal_id)
            .ok_or_else(|| not_found(terminal_id))?;
        Ok(self.project_terminal(record, attached, record.handle.is_completed()))
    }

    fn capture_terminal(
        &self,
        record: &TerminalRecord,
        attached: bool,
        completed: bool,
    ) -> DescriptorProjection {
        DescriptorProjection::new(
            self.project_terminal(record, attached, completed),
            &record.handle,
        )
    }

    fn project_terminal(
        &self,
        record: &TerminalRecord,
        attached: bool,
        completed: bool,
    ) -> TerminalDescriptor {
        let mut session = record.session.clone();
        session.continuity = if !completed && attached {
            TerminalContinuity::Live {
                host_session_id: self.proof.host_session_id.clone(),
                boot_id: self.proof.boot_id.clone(),
                host_incarnation: self.proof.host_incarnation.clone(),
            }
        } else if !completed {
            TerminalContinuity::DetachedSameBoot {
                host_session_id: self.proof.host_session_id.clone(),
                boot_id: self.proof.boot_id.clone(),
                host_incarnation: self.proof.host_incarnation.clone(),
            }
        } else {
            TerminalContinuity::RelaunchAvailable {
                recipe: session.launch.clone(),
                last_exit: record
                    .last_exit
                    .as_ref()
                    .or_else(|| record.handle.completed_without_status())
                    .cloned(),
            }
        };
        TerminalDescriptor {
            screen_lost_after_crash: record.screen_lost_after_crash,
            session,
            activity: record.handle.activity(),
            agent_activity: record.handle.agent_activity(),
            generation: record.handle.generation(),
            event_sequence: record.event_sequence,
            oldest_event_sequence: record
                .events
                .front()
                .map(|(sequence, _)| *sequence)
                .unwrap_or_else(|| record.event_sequence.saturating_add(1)),
            attached,
            transcript: None,
            upgrade_sources: Vec::new(),
            upgrade_relaunches: Vec::new(),
            lineage: record.lineage,
            title: record.display_title.clone(),
        }
    }

    #[cfg(test)]
    pub(crate) fn reserve_spawn(&mut self, terminal_id: TerminalId) -> Result<(), ProtocolError> {
        self.reserve_spawn_for_view(terminal_id, None)
    }

    pub(super) fn retire_terminal(&mut self, terminal_id: TerminalId) -> Option<TerminalRecord> {
        let record = self.remove_terminal_record(terminal_id)?;
        self.execution.remove_console_run_read(terminal_id);
        // A long-lived resident can outlast the bounded publication history.
        // Retain this actual departing worker before absence becomes visible.
        self.published_terminal_workers
            .observe(terminal_id, record.handle.execution_instance());
        self.notification_closed.remove(&terminal_id);
        if let Some(notifications) = &self.notifications {
            notifications.retire(terminal_id);
        }
        if let Some(courier) = &self.mailbox {
            courier.wake();
        }
        let clients: Vec<_> = self
            .subscriptions
            .by_terminal
            .get(&terminal_id)
            .map(|clients| clients.keys().copied().collect())
            .unwrap_or_default();
        for client in clients {
            self.subscriptions.detach(client, terminal_id);
        }
        Some(record)
    }

    pub(super) fn close_terminal_attention(
        &mut self,
        terminal_id: TerminalId,
        expected: Option<&TerminalHandle>,
    ) {
        // Completed descriptors may remain available for history. Explicit
        // closure still withdraws their alerts and fences in-flight observers.
        // Shutdown waits outside this lock: an old receipt must not suppress a
        // replacement worker that acquired the same durable session meanwhile.
        match self.terminals.get(&terminal_id) {
            Some(record) if expected.is_some_and(|handle| record.handle.same_worker(handle)) => {
                self.notification_closed.insert(terminal_id);
            }
            Some(_) => return,
            None => {}
        }
        if let Some(notifications) = &self.notifications {
            notifications.retire(terminal_id);
        }
    }

    #[cfg(test)]
    fn reserve_spawn_for_view(
        &mut self,
        terminal_id: TerminalId,
        paired: Option<&TerminalSession>,
    ) -> Result<(), ProtocolError> {
        self.reserve_spawn_for_view_reserved(terminal_id, paired, None, None, None, false)
    }

    /// A reservation for a spawn of `terminal`, checked as a real one is.
    #[cfg(test)]
    pub(crate) fn reserve_spawn_of(
        &mut self,
        terminal: &TerminalSession,
    ) -> Result<(), ProtocolError> {
        self.reserve_spawn_for_view_reserved(terminal.id, None, None, None, Some(terminal), false)
    }

    /// Reserves `terminal_id` for a spawn whose worker will open `transcript`.
    /// The transcript is held with the reservation, so the resident census
    /// names it before the worker creates the file.
    fn reserve_spawn_for_view_reserved(
        &mut self,
        terminal_id: TerminalId,
        paired: Option<&TerminalSession>,
        transition: Option<&super::chat::TerminalViewReservation<'_>>,
        transcript: Option<&std::path::Path>,
        spawned: Option<&TerminalSession>,
        adopting: bool,
    ) -> Result<(), ProtocolError> {
        let owns_transition = transition.is_some_and(|transition| {
            paired.is_some_and(|source| source.id == terminal_id)
                && transition.authorizes(self, terminal_id)
        });
        if transition.is_some() && !owns_transition {
            return Err(ProtocolError::new(
                ProtocolErrorCode::TerminalUnavailable,
                "The reserved native attachment changed before opening its CLI view",
                true,
            ));
        }
        if self.shutting_down {
            return Err(ProtocolError::new(
                ProtocolErrorCode::TerminalUnavailable,
                "the cagents daemon is shutting down",
                true,
            ));
        }
        if self.retained_terminal_close_conflicts(terminal_id, spawned) {
            return Err(ProtocolError::new(
                ProtocolErrorCode::TerminalUnavailable,
                "This terminal's conversation is closing. Try again after Close finishes.",
                true,
            ));
        }
        let local_startups = self
            .native_actor_startups
            .values()
            .filter_map(super::chat::retained_actor::Startup::local_source);
        if (self.chat_spawning.contains_key(&terminal_id) && !owns_transition)
            || local_startups.clone().any(|source| {
                source.id == terminal_id
                    || source
                        .terminal
                        .as_ref()
                        .is_some_and(|paired| paired.id == terminal_id)
            })
            || self.chats.get(&terminal_id).is_some_and(|record| {
                record.handle.owns_work()
                    && !paired.is_some_and(|terminal| {
                        record.accepts_execution_console(terminal)
                            || (record.returning_terminal
                                && record.session.launch.provider == crate::agent::Provider::Codex)
                    })
            })
        {
            return Err(ProtocolError::new(
                ProtocolErrorCode::TerminalAlreadyExists,
                "Native chat still owns this session; explicitly close it before CLI handoff",
                false,
            ));
        }
        // A Codex CLI on a conversation another pane has claimed would be a
        // second writer of it, and a Close of that pane proves none can start
        // while it reads (see `settle_lost_execution`). A pane's own claim
        // covers its terminal view, its paired console and the terminal it
        // is returning to. Adopting a holder launches nothing.
        let handoff = self.handoff_terminals.get(&terminal_id);
        if let Some(spawned) = spawned.filter(|_| !adopting)
            && self
                .chat_spawning
                .iter()
                .chain(local_startups.map(|source| (&source.id, source)))
                .any(|(id, claim)| {
                    *id != terminal_id
                        && Some(id) != handoff
                        && claim
                            .terminal
                            .as_ref()
                            .is_none_or(|terminal| terminal.id != terminal_id)
                        && claim.launch.provider == crate::agent::Provider::Codex
                        && claim
                            .launch
                            .session_id
                            .as_deref()
                            .is_some_and(|conversation| {
                                super::chat::terminal_runs_codex_conversation(spawned, conversation)
                            })
                })
        {
            return Err(ProtocolError::new(
                ProtocolErrorCode::TerminalUnavailable,
                "This conversation is starting or closing elsewhere in Cagents; open it in a terminal once that finishes",
                true,
            ));
        }
        if self.terminals.len() + self.spawning.len() >= MAX_TERMINALS {
            return Err(ProtocolError::new(
                ProtocolErrorCode::TerminalUnavailable,
                "the cagents daemon reached its terminal limit",
                true,
            ));
        }
        if self.terminals.contains_key(&terminal_id) || !self.spawning.insert(terminal_id) {
            return Err(ProtocolError::new(
                ProtocolErrorCode::TerminalAlreadyExists,
                format!("terminal {terminal_id} already exists"),
                false,
            ));
        }
        if let Some(transcript) = transcript {
            self.spawning_transcripts
                .insert(terminal_id, transcript.to_owned());
        }
        if let Some(spawned) = spawned {
            if spawned.predecessor.is_some() || spawned.recovery_origin.is_some() {
                self.published_terminal_workers.invalidate_absence();
            }
            self.spawning_terminals.insert(terminal_id, spawned.clone());
        }
        self.inventory_changed();
        Ok(())
    }

    /// Whether any of `sessions` runs, or is starting or handing off, here.
    /// A successor joins a lineage only when none of its members does. A
    /// terminal counts until its teardown completes, as long as its authority
    /// can still act.
    pub(super) fn any_live(&self, sessions: &[TerminalId]) -> bool {
        sessions.iter().any(|id| self.is_live(id))
    }

    /// Whether any of `sessions` other than `predecessor` is live, for a
    /// successor whose start has itself proved `predecessor` stopped.
    pub(super) fn any_other_live(&self, sessions: &[TerminalId], predecessor: TerminalId) -> bool {
        sessions
            .iter()
            .any(|id| *id != predecessor && self.is_live(id))
    }

    pub(super) fn is_live(&self, id: &TerminalId) -> bool {
        self.chat_spawning.contains_key(id) || self.is_live_without_chat_reservation(id)
    }

    pub(super) fn is_live_without_chat_reservation(&self, id: &TerminalId) -> bool {
        self.terminals
            .get(id)
            .is_some_and(|record| record.running || !record.handle.is_completed())
            || self.spawning.contains(id)
            || self
                .chats
                .get(id)
                .is_some_and(|record| record.handle.owns_work() || record.returning_terminal)
            || self.chat_handoffs.contains_key(id)
            || self.native_actor_startups.contains_key(id)
            || self.native_closing.contains_key(id)
            || self.historical_chat_retirements.contains_key(id)
    }

    /// A terminal still spawning that will run Codex's CLI on
    /// `conversation`.
    pub(super) fn spawning_codex_conversation(&self, conversation: &str) -> Option<TerminalId> {
        self.spawning_terminals
            .iter()
            .find(|(_, terminal)| {
                super::chat::terminal_runs_codex_conversation(terminal, conversation)
            })
            .map(|(id, _)| *id)
    }

    pub(crate) fn cancel_spawn(&mut self, terminal_id: TerminalId) {
        self.browser_logins_spawning.remove(&terminal_id);
        self.spawning_transcripts.remove(&terminal_id);
        self.spawning_terminals.remove(&terminal_id);
        if self.spawning.remove(&terminal_id) {
            self.inventory_changed();
        }
    }

    fn reserve_browser_login(&mut self, terminal_id: TerminalId) -> Result<(), ProtocolError> {
        if !self.browser_logins_spawning.is_empty()
            || self.terminals.values().any(|record| {
                crate::account::login::is_codex_browser(&record.session.launch)
                    && !record.handle.is_completed()
            })
        {
            return Err(ProtocolError::new(
                ProtocolErrorCode::TerminalUnavailable,
                crate::account::login::BUSY,
                false,
            ));
        }
        self.browser_logins_spawning.insert(terminal_id);
        Ok(())
    }

    /// Records that a restored terminal continues `source`, so clients that
    /// still hold the previous daemon's session find it again.
    fn adopt_upgrade_lineage(
        &mut self,
        source: &TerminalSession,
        previous_sources: &[TerminalSession],
        relaunches: &[crate::terminal_ipc::UpgradeRelaunch],
    ) -> Result<(), ProtocolError> {
        // Source-scoped lookups address the current row by the stable terminal ID.
        if previous_sources
            .iter()
            .any(|previous| previous.id != source.id)
            || relaunches
                .iter()
                .any(|accepted| accepted.source.id != source.id)
        {
            return Err(upgrade_error("Terminal lineage names another terminal"));
        }
        let record = self
            .terminals
            .get_mut(&source.id)
            .ok_or_else(|| not_found(source.id))?;
        let mut sources = previous_sources.to_vec();
        sources.push(source.clone());
        let lineage = crate::terminal_ipc::TerminalLineage::from_history(
            uuid::Uuid::new_v4(),
            &sources,
            relaunches,
        )
        .map_err(|error| upgrade_error(error.to_string()))?;
        record.lineage = Some(lineage);
        record.upgrade_sources = sources;
        record.upgrade_relaunches = relaunches.to_vec();
        self.inventory_changed();
        self.detach(0, source.id)
    }

    /// Records what an installed worker inherits from the holder it adopted:
    /// its lineage, whether the screen was lost, and the conversation's
    /// resume hint. Runs whether or not its source publication succeeded, so
    /// an original kept for recovery still resolves by every earlier source.
    fn record_adopted_original(
        &mut self,
        recovery: &crate::terminal::holder::Recovery,
        screen_lost: bool,
        resume_hint: Option<&str>,
    ) -> Result<(), ProtocolError> {
        let record = self
            .terminals
            .get_mut(&recovery.source.id)
            .ok_or_else(|| not_found(recovery.source.id))?;
        record.screen_lost_after_crash = screen_lost;
        // The worker learns a conversation's identity only from output it
        // sees, which the previous daemon already saw.
        if let Some(hint) = resume_hint {
            record.set_resume_hint(Some(hint));
        }
        self.adopt_upgrade_lineage(
            &recovery.source,
            &recovery.previous_sources,
            &recovery.relaunches,
        )
    }

    #[cfg(test)]
    pub(crate) fn finish_spawn(
        &mut self,
        client_id: ClientId,
        session: TerminalSession,
        handle: TerminalHandle,
        initially_visible: bool,
    ) -> Result<TerminalDescriptor, ProtocolError> {
        self.finish_spawn_with_execution(
            super::model::terminal_sources::PublishedTerminal::fixture(),
            client_id,
            session,
            handle,
            initially_visible,
            None,
            None,
        )
    }

    #[cfg(test)]
    fn finish_spawn_with_execution(
        &mut self,
        _published: super::model::terminal_sources::PublishedTerminal,
        client_id: ClientId,
        session: TerminalSession,
        handle: TerminalHandle,
        initially_visible: bool,
        execution_recipe: Option<crate::model::LaunchRecipe>,
        execution_environment: Option<crate::terminal_ipc::ChatExecutionEnvironment>,
    ) -> Result<TerminalDescriptor, ProtocolError> {
        let id = session.id;
        let instance = handle.execution_instance();
        self.install_startup_parent(
            Some(client_id),
            session,
            handle,
            initially_visible,
            execution_recipe,
            execution_environment,
        )?;
        let descriptor = self.descriptor(client_id, id)?;
        self.published_terminal_workers.observe(id, instance);
        self.rearm_output(client_id, id);
        self.publish_worker(client_id, id);
        Ok(descriptor)
    }

    /// Installs a starting terminal's worker, attaching `subscriber` hidden
    /// when the request came from a client that will present it.
    fn install_startup_parent(
        &mut self,
        subscriber: Option<ClientId>,
        mut session: TerminalSession,
        handle: TerminalHandle,
        initially_visible: bool,
        execution_recipe: Option<crate::model::LaunchRecipe>,
        execution_environment: Option<crate::terminal_ipc::ChatExecutionEnvironment>,
    ) -> Result<(), ProtocolError> {
        let terminal_id = session.id;
        self.cancel_spawn(terminal_id);
        if self.shutting_down {
            return Err(ProtocolError::new(
                ProtocolErrorCode::TerminalUnavailable,
                "the cagents daemon accepted shutdown while this terminal was spawning",
                false,
            ));
        }
        session.resume_hint =
            crate::model::agent_recovery::observed_hint_from_launch(&session.launch);
        self.inventory_changed();
        self.notification_closed.remove(&terminal_id);
        self.terminal_completions.watch(terminal_id, &handle);
        self.terminals.insert(
            terminal_id,
            TerminalRecord {
                screen_lost_after_crash: false,
                presentation_watermark: 0,
                session,
                chat_handoff: None,
                handle,
                options: TerminalSpawnOptions::default(),
                execution_environment,
                execution_recipe,
                lineage: None,
                upgrade_sources: Vec::new(),
                upgrade_relaunches: Vec::new(),
                running: true,
                completion_observed: false,
                last_exit: None,
                event_sequence: 0,
                events: VecDeque::new(),
                conversation_title: None,
                display_title: None,
                working_directory: None,
                agent_provider: None,
            },
        );
        // This is the live terminal even if saving its pane fails later.
        if let Some(courier) = &self.mailbox {
            courier.wake();
        }
        let Some(client_id) = subscriber else {
            return Ok(());
        };
        let visibility = if initially_visible {
            TerminalVisibility::Visible
        } else {
            TerminalVisibility::Hidden
        };
        self.subscriptions
            .attach(client_id, terminal_id, visibility);
        Ok(())
    }

    fn attached_terminal(
        &self,
        client_id: ClientId,
        terminal_id: TerminalId,
    ) -> Result<&TerminalRecord, ProtocolError> {
        if !self.subscriptions.attached(client_id, terminal_id) {
            return Err(ProtocolError::new(
                ProtocolErrorCode::PermissionDenied,
                format!("client is not attached to terminal {terminal_id}"),
                false,
            ));
        }
        self.terminals
            .get(&terminal_id)
            .ok_or_else(|| not_found(terminal_id))
    }

    #[cfg(test)]
    pub(crate) fn handle(
        &self,
        client_id: ClientId,
        terminal_id: TerminalId,
    ) -> Result<TerminalHandle, ProtocolError> {
        let record = self.attached_terminal(client_id, terminal_id)?;
        if !record.running {
            return Err(ProtocolError::new(
                ProtocolErrorCode::TerminalUnavailable,
                format!("terminal {terminal_id} has exited and can only be relaunched"),
                true,
            ));
        }
        Ok(record.handle.clone())
    }

    /// A retained final grid can gain or lose UI focus after its process exits.
    /// Presentation and input still belong to a PTY held by descendants, even
    /// after its original process no longer grants process-control authority.
    pub(crate) fn surface_handle(
        &self,
        client_id: ClientId,
        terminal_id: TerminalId,
    ) -> Result<TerminalHandle, ProtocolError> {
        let record = self.attached_terminal(client_id, terminal_id)?;
        if record.handle.is_completed() {
            return Err(ProtocolError::terminal_output_completed());
        }
        Ok(record.handle.clone())
    }

    /// Read-only history and presentation remain available after PTY teardown.
    pub(crate) fn history_handle(
        &self,
        client_id: ClientId,
        terminal_id: TerminalId,
    ) -> Result<TerminalHandle, ProtocolError> {
        Ok(self
            .attached_terminal(client_id, terminal_id)?
            .handle
            .clone())
    }

    #[cfg(test)]
    pub(crate) fn focus_handle(
        &self,
        client_id: ClientId,
        terminal_id: TerminalId,
    ) -> Result<Option<TerminalHandle>, ProtocolError> {
        let record = self.attached_terminal(client_id, terminal_id)?;
        Ok((!record.handle.is_completed()).then(|| record.handle.clone()))
    }

    /// Releasing presentation credit is not a process mutation. A shell's exit
    /// does not imply PTY EOF: descendants may still be producing output.
    /// Return the handle; acknowledgment may synchronously wake the host and
    /// must be performed by the caller after releasing the host lock.
    pub(crate) fn redraw_ack_handle(
        &self,
        client_id: ClientId,
        terminal_id: TerminalId,
        generation: u64,
    ) -> Result<TerminalHandle, ProtocolError> {
        let record = self.attached_terminal(client_id, terminal_id)?;
        if generation
            > self
                .subscriptions
                .viewports
                .get(&(client_id, terminal_id))
                .map_or(record.handle.generation(), |view| view.revision)
        {
            return Err(ProtocolError::new(
                ProtocolErrorCode::InvalidRequest,
                "cannot acknowledge a terminal generation that was not published",
                false,
            ));
        }
        Ok(record.handle.clone())
    }

    pub(crate) fn replay_events(
        &self,
        terminal_id: TerminalId,
        after_sequence: u64,
    ) -> Result<Vec<(u64, WireTerminalEvent)>, ProtocolError> {
        let record = self
            .terminals
            .get(&terminal_id)
            .ok_or_else(|| not_found(terminal_id))?;
        let title = record
            .conversation_title
            .iter()
            .filter(|(sequence, _)| {
                *sequence > after_sequence
                    && record
                        .events
                        .front()
                        .is_none_or(|(first, _)| sequence < first)
            })
            .map(|(sequence, title)| {
                (
                    *sequence,
                    WireTerminalEvent::ConversationTitleChanged {
                        title: title.clone(),
                    },
                )
            });
        let events = record
            .events
            .iter()
            .filter(|(sequence, _)| *sequence > after_sequence)
            .cloned();
        let cwd = record
            .working_directory
            .iter()
            .filter(|(sequence, _)| {
                *sequence > after_sequence
                    && record
                        .events
                        .front()
                        .is_none_or(|(first, _)| sequence < first)
            })
            .map(|(sequence, path)| {
                (
                    *sequence,
                    WireTerminalEvent::WorkingDirectoryChanged { path: path.clone() },
                )
            });
        let mut replay: Vec<_> = title.chain(cwd).chain(events).collect();
        replay.sort_by_key(|(sequence, _)| *sequence);
        Ok(replay)
    }

    /// Called with exclusive control admission and window-launch fences held.
    /// Existing processes can change cwd without asking the daemon, so automatic
    /// cleanup waits for global process quiescence, not a cached cwd match.
    pub(super) fn allow_automatic_worktree_cleanup(
        &mut self,
        client: ClientId,
        windows: &[crate::instance::VerifiedWindow],
    ) -> Result<(), String> {
        // Account probes/creation now retain a physical reservation instead
        // of the global writer. They can still own operands inside this tree.
        if !self
            .account_lifecycle
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_empty()
        {
            return Err("An account operation is still using its credential directories".into());
        }
        let verified = |id: &ClientId| {
            self.client_peers
                .get(id)
                .and_then(|peer| peer.pid)
                .is_some_and(|pid| windows.iter().any(|window| window.pid() == pid))
        };
        if !verified(&client) || self.model_watchers.iter().any(|id| !verified(id)) {
            return Err("A window has not established directory protection".into());
        }
        if self.shutting_down
            || self.upgrade.is_some()
            || self.inventory_count() != 0
            // An original Child can remain ours after its hosted record is
            // detached or removed, including before holder discovery exists.
            || crate::daemon::child_reaper::has_outstanding_ownership()
            || !self.browser_logins_spawning.is_empty()
            || !self.execution_startups.is_empty()
            || !self.chat_bindings.is_empty()
            || !self.chat_handoffs.is_empty()
            || !self.native_closing.is_empty()
            || !self.native_adoption_failures.is_empty()
        {
            return Err("Hosted process ownership has not settled".into());
        }
        let registry = self
            .model
            .as_ref()
            .ok_or("The session registry is unavailable")?;
        if !registry.cleanup_execution_is_quiescent()?
            || !registry.active_automation_firings()?.is_empty()
        {
            return Err("Accepted or uncertain background work has not settled".into());
        }
        if let Some(store) = &self.upgrade_evidence
            && store.load()?.is_some_and(|checkpoint| {
                !checkpoint.terminals.is_empty()
                    || !checkpoint.carried.is_empty()
                    || !checkpoint.chats.is_empty()
            })
        {
            return Err("Retained upgrade ownership has not settled".into());
        }
        // Recovery discovery is intentionally tolerant of unrelated records;
        // cleanup instead preserves every remaining record it cannot disprove.
        let boot = crate::daemon::read_boot_id().map_err(|error| error.to_string())?;
        for kind in [
            crate::daemon::holder_registry::Kind::Terminal,
            crate::daemon::holder_registry::Kind::Native,
        ] {
            let directory = crate::daemon::holder_registry::directory(kind)?;
            crate::daemon::holder_registry::discover(&directory, &boot, kind)?;
            for entry in std::fs::read_dir(&directory).map_err(|error| error.to_string())? {
                let path = entry.map_err(|error| error.to_string())?.path();
                if path
                    .extension()
                    .is_some_and(|extension| extension == "json")
                {
                    return Err("Detached or uncertain holder ownership remains".into());
                }
            }
        }
        Ok(())
    }

    fn inventory_count(&mut self) -> u64 {
        let mut count = (self.spawning.len() + self.chat_spawning.len()) as u64;
        let mut completed = 0;
        for record in self.chats.values_mut() {
            if !record.completion_observed
                && !record.handle.owns_work()
                && !record.returning_terminal
            {
                record.completion_observed = true;
                completed += 1;
            }
            if !record.completion_observed {
                count += 1;
            }
        }
        for record in self.terminals.values_mut() {
            if !record.completion_observed && record.handle.is_completed() {
                record.completion_observed = true;
                completed += 1;
            }
            if !record.completion_observed {
                count += 1;
            }
        }
        if completed != 0 {
            self.inventory_generation += completed;
            self.tally_updates.notify_one();
        }
        count
    }

    pub(crate) fn shutdown_preflight(
        &mut self,
        now: Instant,
    ) -> Result<ShutdownPreflight, ShutdownOutcome> {
        if self.shutting_down {
            return Err(ShutdownOutcome::AlreadyShuttingDown);
        }
        if self.shutdown_capabilities.len() == MAX_SHUTDOWN_CAPABILITIES {
            self.shutdown_capabilities.pop_front();
        }
        let live_terminals = self.inventory_count();
        let (background_subagents, background_identity) = self.background_impact();
        let capability = ShutdownCapability {
            proof: (*self.proof).clone(),
            token: uuid::Uuid::new_v4().to_string(),
            inventory_generation: self.inventory_generation,
            live_terminals,
            background_subagents,
            background_identity,
            expires_at_unix_ms: unix_time_ms() + SHUTDOWN_CONFIRMATION_TTL.as_millis() as i64,
        };
        self.shutdown_capabilities
            .push_back((capability.clone(), now + SHUTDOWN_CONFIRMATION_TTL));
        Ok(ShutdownPreflight { capability })
    }

    fn background_impact(&self) -> (u64, String) {
        use sha2::{Digest, Sha256};
        let mut tasks: Vec<_> = self
            .chats
            .iter()
            .filter(|(_, record)| record.handle.owns_work())
            .flat_map(|(&session, record)| {
                record
                    .handle
                    .background_subagents()
                    .into_iter()
                    .map(move |id| (session, id))
            })
            .collect();
        tasks.sort_unstable();
        let mut digest = Sha256::new();
        for (session, task) in &tasks {
            // Session IDs have a fixed UUID spelling. Length-prefix task IDs
            // so provider-controlled separators cannot alias another task.
            digest.update(session.to_string().as_bytes());
            digest.update((task.len() as u64).to_le_bytes());
            digest.update(task.as_bytes());
        }
        let identity = digest
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        (tasks.len() as u64, identity)
    }

    /// A failed in-process launch can still own a provider without a resident
    /// chat. Neither shutdown nor an upgrade checkpoint carries its context.
    pub(super) fn has_local_startup_cleanup(&self) -> bool {
        self.native_actor_startups
            .values()
            .any(|startup| startup.local_source().is_some())
    }

    fn validate_upgrade_capability(
        &mut self,
        capability: &ShutdownCapability,
        now: Instant,
    ) -> Result<(), String> {
        let count = self.inventory_count();
        if self.shutting_down {
            return Err("Daemon is already shutting down".into());
        }
        if !self.terminal_retirements.is_empty() {
            return Err("Terminal retirement is not confirmed; retry after cleanup settles or explicitly close the retained result".into());
        }
        if capability.proof != *self.proof {
            return Err("Daemon changed; obtain a new upgrade preflight".into());
        }
        let Some((stored, deadline)) = self
            .shutdown_capabilities
            .iter()
            .find(|(stored, _)| stored.token == capability.token)
        else {
            return Err("Invalid upgrade capability; obtain a new preflight".into());
        };
        if stored != capability || now >= *deadline {
            return Err("Invalid or expired upgrade capability; obtain a new preflight".into());
        }
        if capability.inventory_generation != self.inventory_generation
            || capability.live_terminals != count
            || (
                capability.background_subagents,
                capability.background_identity.clone(),
            ) != self.background_impact()
        {
            return Err(INVENTORY_CHANGED.into());
        }
        if !self.spawning.is_empty() || !self.chat_spawning.is_empty() {
            return Err(
                "Sessions are still starting; wait for reservations to settle and retry".into(),
            );
        }
        if self.has_local_startup_cleanup() {
            return Err(LOCAL_STARTUP_CLEANUP_MESSAGE.into());
        }
        // This observes only already-published external custody. A worker or
        // join lane can publish later without taking control_gate; this is not
        // an exit-wide absence fence. Both prepare and commit validate here.
        if crate::daemon::child_reaper::has_retained_ownership() {
            return Err(RETAINED_CHILD_CLEANUP_MESSAGE.into());
        }
        Ok(())
    }

    /// Call under the host lock: the predicate and spawn fence are indivisible.
    pub(crate) fn shutdown(
        &mut self,
        operation: ShutdownOperation,
        now: Instant,
    ) -> ShutdownOutcome {
        let count = self.inventory_count();
        let retry = self.ordinary_exit_cleanup_failed()
            && matches!(operation, ShutdownOperation::Stop { .. });
        if let ShutdownOperation::Stop { require_empty, .. } = operation
            && !retry
            && (!self.chat_spawning.is_empty()
                || self
                    .chats
                    .values()
                    .any(|record| record.handle.owns_work() || record.returning_terminal))
        {
            // Native chats own work, so this stop is refused for confirmation,
            // not because the caller demanded an empty daemon. Reporting
            // `EmptyRequired` for a plain `cagents daemon stop` told the user
            // they had asked for something they never asked for.
            return if require_empty {
                ShutdownOutcome::EmptyRequired {
                    current_count: count,
                }
            } else {
                ShutdownOutcome::ConfirmationRequired {
                    current_count: count,
                }
            };
        }
        let (require_empty, expected_generation) = match operation {
            ShutdownOperation::Stop {
                require_empty,
                expected_generation,
            } => (require_empty, expected_generation),
            ShutdownOperation::Confirm { capability } => {
                if capability.proof != *self.proof {
                    return ShutdownOutcome::DaemonRestarted;
                }
                let Some((stored, deadline)) = self
                    .shutdown_capabilities
                    .iter()
                    .find(|(stored, _)| stored.token == capability.token)
                else {
                    return ShutdownOutcome::InvalidCapability;
                };
                if stored != &capability {
                    return ShutdownOutcome::InvalidCapability;
                }
                if now >= *deadline {
                    return ShutdownOutcome::Expired;
                }
                if (
                    capability.background_subagents,
                    capability.background_identity.clone(),
                ) != self.background_impact()
                {
                    return ShutdownOutcome::InventoryChanged {
                        current_count: count,
                    };
                }
                (false, Some(capability.inventory_generation))
            }
            ShutdownOperation::Preflight => return ShutdownOutcome::InvalidCapability,
        };
        if self.shutting_down && !retry {
            return ShutdownOutcome::AlreadyShuttingDown;
        }
        if expected_generation.is_some_and(|generation| generation != self.inventory_generation) {
            return ShutdownOutcome::InventoryChanged {
                current_count: count,
            };
        }
        if require_empty && count != 0 {
            return ShutdownOutcome::EmptyRequired {
                current_count: count,
            };
        }
        if retry {
            self.retry_failed_ordinary_exit_cleanup();
        }
        self.begin_shutdown();
        ShutdownOutcome::Accepted {
            live_terminals_before: count,
            termination_requested: true,
        }
    }

    fn begin_shutdown(&mut self) {
        self.shutting_down = true;
        self.shutdown_signal.send_replace(());
        self.mail_posted.notify();
    }

    /// Check and subscribe under the same lock. A shutdown between subscribing
    /// and the first poll remains visible, even if startup recovery reopens.
    pub(super) fn watch_shutdown(&self) -> Result<tokio::sync::watch::Receiver<()>, ProtocolError> {
        if self.shutting_down {
            return Err(ProtocolError::daemon_shutdown_committed());
        }
        Ok(self.shutdown_signal.subscribe())
    }

    pub(super) fn begin_ordinary_exit_control(&mut self) {
        self.ordinary_exit_control_pending = true;
        self.begin_shutdown();
        self.shutdown_requested = true;
    }

    pub(super) fn ordinary_exit_admitted(&self) -> bool {
        self.ordinary_exit_control_pending || self.ordinary_exit_cleanup_pending
    }

    pub(super) fn begin_ordinary_exit_cleanup(&mut self) {
        self.ordinary_exit_control_pending = false;
        self.ordinary_exit_cleanup_pending = true;
        self.begin_shutdown();
        self.shutdown_requested = true;
    }

    pub(super) fn ordinary_exit_cleanup_pending(&self) -> bool {
        self.ordinary_exit_cleanup_pending
    }

    pub(super) fn fail_ordinary_exit_cleanup(&mut self, failed_attempts: u8) {
        self.ordinary_exit_cleanup_failure = Some(failed_attempts);
    }

    pub(super) fn ordinary_exit_cleanup_failed(&self) -> bool {
        self.ordinary_exit_cleanup_failure.is_some()
    }

    pub(super) fn retry_failed_ordinary_exit_cleanup(&mut self) {
        if self.ordinary_exit_cleanup_failed() && !self.ordinary_exit_cleanup_retry {
            self.ordinary_exit_cleanup_retry = true;
            crate::daemon::wake();
        }
    }

    pub(super) fn take_ordinary_exit_cleanup_retry(&mut self) -> bool {
        std::mem::take(&mut self.ordinary_exit_cleanup_retry)
    }

    pub(super) fn begin_ordinary_exit_cleanup_attempt(&mut self) {
        self.ordinary_exit_cleanup_failure = None;
    }

    pub(super) fn shutdown_state(&self) -> crate::terminal_ipc::ShutdownState {
        use crate::terminal_ipc::ShutdownState;

        match self.ordinary_exit_cleanup_failure {
            Some(failed_attempts) => ShutdownState::CleanupFailed { failed_attempts },
            None if self.shutting_down => ShutdownState::Draining,
            None => ShutdownState::Running,
        }
    }

    pub(super) fn terminal_close_admission_open(&self) -> bool {
        !self.ordinary_exit_registration_closed
            && (!self.shutting_down || self.ordinary_exit_cleanup_pending)
    }

    /// Called only after the exit caller holds the core's sealed absence
    /// proof. Includes clients registered during the pending cleanup interval.
    pub(super) fn close_ordinary_exit_registration(&mut self) -> Vec<Arc<DeliveryQueue>> {
        self.ordinary_exit_registration_closed = true;
        self.clients.values().cloned().collect()
    }

    pub(super) fn begin_custody_reply(&mut self, client: ClientId) -> Result<(), ProtocolError> {
        if self.ordinary_exit_registration_closed {
            return Err(ProtocolError::new(
                ProtocolErrorCode::TerminalUnavailable,
                "Ordinary daemon exit has sealed child cleanup and client delivery",
                false,
            ));
        }
        if !self.custody_replies.insert(client) {
            return Err(ProtocolError::new(
                ProtocolErrorCode::Internal,
                "This connection already holds a start or Close reply",
                false,
            ));
        }
        Ok(())
    }

    pub(super) fn finish_custody_reply(&mut self, client: ClientId) {
        if self.custody_replies.remove(&client) && self.ordinary_exit_cleanup_pending {
            crate::daemon::wake();
        }
    }

    pub(super) fn ordinary_exit_cleanup_blocked(&self) -> bool {
        self.startup_blocks_shutdown()
            || !self.custody_replies.is_empty()
            || !self.terminal_retirements.is_empty()
    }

    pub(super) fn startup_recovery(&self) -> Option<&str> {
        #[cfg(debug_assertions)]
        if let Some(held) = super::fixture_startup_recovery::held() {
            return Some(held.detail());
        }
        self.startup_recovery.as_deref().or_else(|| {
            (!self.startup_custody.is_empty())
                .then_some("Original terminal ownership is awaiting its startup outcome")
        })
    }

    pub(super) fn may_restore_session_notice(&self, id: TerminalId) -> bool {
        self.terminals.contains_key(&id)
            || self.chats.contains_key(&id)
            || self.spawning.contains(&id)
            || self.chat_spawning.contains_key(&id)
            || self.handoff_terminals.contains_key(&id)
            || self.chat_handoffs.contains_key(&id)
            || self.native_closing.contains_key(&id)
            || self.native_actor_startups.contains_key(&id)
            || self.startup_custody_contains(id)
            || self
                .upgrade_chats
                .values()
                .flatten()
                .any(|source| source.source.id == id)
    }

    pub(super) fn startup_custody_contains(&self, id: TerminalId) -> bool {
        self.startup_custody.contains(&id)
    }

    /// The update checkpoint this daemon's restore accepted, which names every
    /// original its recovery may still hold.
    pub(super) fn retained_startup_checkpoint(
        &self,
    ) -> Option<&crate::upgrade::handoff::Checkpoint> {
        self.retained_startup_checkpoint.as_ref()
    }

    pub(in crate::host) fn pause_update_terminals(&mut self, ids: &[TerminalId]) {
        self.paused_update_terminals.extend(ids.iter().copied());
    }

    /// A retained failure outranks custody still awaiting its outcome: it is
    /// never cleared, so waiting on the remaining custody cannot finish startup.
    pub(super) fn startup_state(&self) -> StartupState {
        let state = self.startup_state_before_publication();
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if self.publishing_startup && state == StartupState::Ready {
            return StartupState::Restoring { awaiting: 0 };
        }
        state
    }

    pub(super) fn startup_state_before_publication(&self) -> StartupState {
        #[cfg(debug_assertions)]
        if let Some(held) = super::fixture_startup_recovery::held() {
            return held.state();
        }
        self.startup_ownership_state()
    }

    /// A snapshot for background admission. The development fixture reads
    /// its marker separately, outside the control gate and host lock.
    pub(super) fn startup_ready_from_state(&self) -> bool {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if self.publishing_startup {
            return false;
        }
        self.startup_ownership_state() == StartupState::Ready
    }

    fn startup_ownership_state(&self) -> StartupState {
        #[cfg(target_os = "macos")]
        if let Some(update) = &self.parked_update {
            return StartupState::Restoring {
                awaiting: update.promotions.len() as u64,
            };
        }
        match &self.startup_recovery {
            Some(detail) => StartupState::Retained {
                detail: detail.clone(),
            },
            None if self.startup_custody.is_empty() => StartupState::Ready,
            None => StartupState::Restoring {
                awaiting: self.startup_custody.len() as u64,
            },
        }
    }

    fn settle_startup_custody(&mut self, id: &TerminalId) {
        if self.startup_custody.remove(id) {
            if self.startup_state() == StartupState::Ready {
                self.recheck_history_readers();
            }
            crate::daemon::wake();
        }
    }

    #[cfg(test)]
    pub(in crate::host) fn retain_startup_checkpoint_for_test(
        &mut self,
        checkpoint: crate::upgrade::handoff::Checkpoint,
    ) {
        self.retained_startup_checkpoint = Some(checkpoint);
    }

    #[cfg(test)]
    pub(in crate::host) fn await_startup_for_test(&mut self, id: TerminalId) {
        self.startup_custody.insert(id);
    }

    pub(super) fn retain_startup_recovery(&mut self, message: String) {
        if self.startup_recovery.is_none() {
            self.startup_recovery = Some(message);
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            if self.publishing_startup {
                crate::daemon::wake();
            }
        }
        // A late startup result cannot revoke already-owned ordinary exit.
        if !self.ordinary_exit_admitted() {
            if self.shutting_down
                && let Some(courier) = &self.mailbox
            {
                courier.wake();
            }
            self.shutting_down = false;
            self.shutdown_requested = false;
        }
    }

    pub(super) fn startup_closed(&mut self, id: TerminalId, handle: &TerminalHandle) {
        if handle.is_completed()
            && self
                .terminals
                .get(&id)
                .is_some_and(|record| record.handle.same_worker(handle))
        {
            self.settle_startup_custody(&id);
            if self
                .publication_pending
                .get(&id)
                .is_some_and(|p| p.handle.same_worker(handle))
            {
                self.publication_pending.remove(&id);
            }
            if self.ordinary_exit_cleanup_pending {
                // An adopted holder may have no local reaper credit. Exact
                // checked Close must wake the exit caller even if its client
                // remains connected and no reaper epoch changes.
                crate::daemon::wake();
            }
        }
    }

    /// Whether an original recovery holds still runs. Work started during
    /// the hold is independent of it and stops as on any shutdown.
    pub(super) fn recovery_owns_work(&self) -> bool {
        let held = |id: &TerminalId| !self.recovery_independence.contains(*id);
        self.startup_recovery().is_some()
            && (self
                .terminals
                .iter()
                .any(|(id, record)| held(id) && !record.handle.is_completed())
                || self
                    .chats
                    .iter()
                    .any(|(id, record)| held(id) && record.handle.owns_work()))
    }

    pub(super) fn startup_blocks_shutdown(&self) -> bool {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if self.publishing_startup {
            return true;
        }
        !self.startup_custody.is_empty() || self.recovery_owns_work()
    }

    pub(crate) fn request_shutdown(&mut self) {
        if self.startup_blocks_shutdown() {
            // A signal or ordinary stop is not actor-specific permission to
            // discard a committed replay prefix. Keep the recovery listener.
            return;
        }
        self.begin_shutdown();
        self.shutdown_requested = true;
    }

    pub(crate) fn is_shutting_down(&self) -> bool {
        self.shutdown_requested
    }

    pub(crate) fn graceful_shutdown(&mut self) -> (Vec<TerminalHandle>, Vec<Arc<DeliveryQueue>>) {
        if self.startup_blocks_shutdown() {
            return (Vec::new(), Vec::new());
        }
        self.begin_shutdown();
        let handles = self
            .terminals
            .values()
            .map(|record| record.handle.clone())
            .collect();
        let deliveries = self.clients.values().cloned().collect();
        self.subscriptions = Subscriptions::default();
        (handles, deliveries)
    }
}

/// What [`HostState::validate_upgrade_capability`] answers once the inventory
/// moved since the capability was minted.
const INVENTORY_CHANGED: &str = "Daemon inventory changed; obtain a new upgrade preflight";

/// A confirmed preparation's refusal, as the update should take it. Its
/// capability is minted by the same request, so an inventory that moved
/// since, as when a turn the update interrupted ends its background tasks, is
/// busy: nothing is saved yet, and the update asks again with a fresh
/// capability, which is checked against what the person confirmed.
pub(super) fn confirmed_preparation_refusal(error: ProtocolError) -> ProtocolError {
    if error.message == INVENTORY_CHANGED {
        tracing::info!("update preparation retries after the inventory moved");
        ProtocolError::daemon_busy()
    } else {
        error
    }
}

/// Busy, retried by the update, because a terminal's input has yet
/// to reach its program; `refusal` says which terminal, should the update
/// stop retrying.
pub(super) fn terminal_input_busy(refusal: String) -> ProtocolError {
    ProtocolError::new(ProtocolErrorCode::DaemonBusy, refusal, true)
}

fn terminal_preparation_refusal(refusal: crate::terminal::InputHandoffRefusal) -> ProtocolError {
    if refusal.is_settling() {
        tracing::info!(%refusal, "update preparation waits for terminal input to settle");
        terminal_input_busy(refusal.to_string())
    } else {
        upgrade_error(refusal.to_string())
    }
}

fn upgrade_error(message: impl Into<String>) -> ProtocolError {
    ProtocolError::new(ProtocolErrorCode::InvalidRequest, message, false)
}

/// How an upgrade restarts an agent it cannot resume exactly. Only an agent
/// its provider says has no conversation yet starts a fresh one; any other
/// reopens the provider's resume picker, so a conversation the agent moved to
/// without cagents seeing it is still one choice away rather than lost.
fn upgrade_relaunch(
    agent: &crate::model::agent_recovery::AgentProcess,
) -> Option<(crate::model::LaunchRecipe, &'static str)> {
    use crate::model::agent_recovery;
    if agent_recovery::fresh_omp_session(agent).is_some() {
        return agent_recovery::fresh_recipe(&agent.recovery).map(|recipe| (recipe, "fresh"));
    }
    agent_recovery::picker_recipe(&agent.recovery).map(|recipe| (recipe, "resume picker"))
}

/// Names a terminal whose running job would be lost by the upgrade: what is
/// running, where, and which terminal it is, so the user can find it in the
/// sidebar without opening each one.
fn describe_upgrade_blocker(source: &TerminalSession) -> String {
    let launch = &source.launch;
    let mut command = launch.program.clone();
    for argument in &launch.arguments {
        command.push(' ');
        command.push_str(argument);
    }
    format!(
        "{command} in {} (terminal {})",
        launch.working_directory.display(),
        source.id
    )
}

fn upgrade_blockers_message(blockers: &[String], relaunch_agents: bool) -> String {
    // "Active work" is narrower than it sounds, and the message says so: the
    // session's process cannot be resumed after the daemon restarts, only
    // started again, and the upgrade will not make that choice for the user.
    let mut message = String::from(
        "These active terminals cannot be checkpointed automatically. The updater can stop the terminal service after listing the affected work for confirmation.",
    );
    message.push_str(if relaunch_agents {
        " These jobs require the stopped-pane fallback:"
    } else {
        " These sessions require the stopped-pane fallback:"
    });
    for blocker in blockers {
        message.push_str("\n  ");
        message.push_str(blocker);
    }
    message
}

/// Caller holds control_gate throughout reversible snapshots and durable commit.
pub(super) fn prepare_upgrade(
    host: &SharedHost,
    capability: ShutdownCapability,
    relaunch_agents: bool,
) -> Result<(u64, u64), ProtocolError> {
    let holders = holder_directory()
        .inspect_err(|error| {
            tracing::warn!(%error, "no directory for holders; upgrade restarts every terminal")
        })
        .ok();
    prepare_upgrade_with_policy(
        host,
        capability,
        relaunch_agents,
        holders.as_deref(),
        crate::upgrade::handoff::Store::discover,
    )
}

/// Typed update consent promises that carried processes continue. Refuse an
/// unavailable preservation boundary rather than silently choosing relaunch.
pub(super) fn prepare_preserving_upgrade(
    host: &SharedHost,
    capability: ShutdownCapability,
    relaunch_agents: bool,
) -> Result<(u64, u64), ProtocolError> {
    let holders = holder_directory().map_err(upgrade_error)?;
    prepare_upgrade_with_carry_policy(
        host,
        capability,
        relaunch_agents,
        Some(&holders),
        true,
        crate::upgrade::handoff::Store::discover,
    )
}

fn validate_terminal_upgrade_environment(
    recipe: &crate::model::LaunchRecipe,
    execution: &crate::terminal_ipc::ChatExecutionEnvironment,
) -> Result<(), ProtocolError> {
    let provider = crate::agent::Provider::from_program(&recipe.program).ok_or_else(|| {
        upgrade_error("Cannot verify the returned terminal's execution environment for upgrade")
    })?;
    let mut restored = crate::model::agent_recovery::fresh_native_environment(provider, false);
    restored.extend(recipe.environment.clone());
    recipe.withhold_environment(&mut restored);
    if !crate::account::same_execution_settings(&execution.0, &restored) {
        return Err(upgrade_error(
            "Terminal execution environment cannot survive daemon upgrade without losing selected credentials or account settings. The updater can restore this terminal stopped after confirmation; no source was stopped",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod terminal_upgrade_environment_tests {
    use super::*;

    fn antigravity() -> crate::model::LaunchRecipe {
        crate::model::LaunchRecipe {
            program: "agy".into(),
            arguments: Vec::new(),
            working_directory: "/".into(),
            environment: [("AGY_SETTING".to_owned(), "chosen".to_owned())].into(),
            unset_environment: Default::default(),
        }
    }

    #[test]
    fn an_antigravity_chat_returned_to_its_terminal_survives_an_upgrade() {
        let recipe = antigravity();
        let mut fresh = crate::model::agent_recovery::fresh_native_environment(
            crate::agent::Provider::Antigravity,
            false,
        );
        fresh.extend(recipe.environment.clone());
        // Returned before cagents pinned Antigravity's sign-in to a file.
        let unpinned = crate::terminal_ipc::ChatExecutionEnvironment(fresh.clone());
        validate_terminal_upgrade_environment(&recipe, &unpinned).unwrap();
        // Returned from a chat that ran with it pinned.
        let mut pinned = fresh.clone();
        crate::account::pin_credential_storage(
            crate::agent::Provider::Antigravity,
            &mut pinned,
            &mut Default::default(),
        );
        assert_ne!(pinned, fresh);
        let pinned = crate::terminal_ipc::ChatExecutionEnvironment(pinned);
        validate_terminal_upgrade_environment(&recipe, &pinned).unwrap();
        // Anything else that differs still refuses the upgrade.
        let mut changed = pinned.0.clone();
        changed.insert("AGY_SETTING".into(), "other".into());
        let changed = crate::terminal_ipc::ChatExecutionEnvironment(changed);
        assert!(validate_terminal_upgrade_environment(&recipe, &changed).is_err());
    }
}

#[cfg(test)]
pub(super) fn prepare_upgrade_with(
    host: &SharedHost,
    capability: ShutdownCapability,
    discover: impl FnOnce() -> Result<crate::upgrade::handoff::Store, String>,
) -> Result<(u64, u64), ProtocolError> {
    prepare_upgrade_with_policy(host, capability, false, None, discover)
}

/// `holders` is where carried terminals' holders wait; without it, every
/// terminal is restarted as it was before carrying.
fn prepare_upgrade_with_policy(
    host: &SharedHost,
    capability: ShutdownCapability,
    relaunch_agents: bool,
    holders: Option<&std::path::Path>,
    discover: impl FnOnce() -> Result<crate::upgrade::handoff::Store, String>,
) -> Result<(u64, u64), ProtocolError> {
    prepare_upgrade_with_carry_policy(host, capability, relaunch_agents, holders, false, discover)
}

fn prepare_upgrade_with_carry_policy(
    host: &SharedHost,
    capability: ShutdownCapability,
    relaunch_agents: bool,
    holders: Option<&std::path::Path>,
    require_continuity: bool,
    discover: impl FnOnce() -> Result<crate::upgrade::handoff::Store, String>,
) -> Result<(u64, u64), ProtocolError> {
    use crate::upgrade::handoff::{Carried, Chat, Checkpoint, Terminal};
    // What can stop a carry is checked now, while the upgrade can still be
    // refused: past this point a terminal that fails to carry is lost if a
    // restart cannot stand in for its running job.
    let holders = if require_continuity {
        let holders = holders.ok_or_else(|| {
            upgrade_error(
                "No terminal preservation directory is available; update was not committed",
            )
        })?;
        crate::secure_file::prepare_private_directory(holders).map_err(|error| {
            upgrade_error(format!(
                "Cannot prepare terminal preservation: {error}; update was not committed"
            ))
        })?;
        Some(holders)
    } else {
        holders.filter(|holders| {
            crate::secure_file::prepare_private_directory(holders)
                .inspect_err(|error| {
                    tracing::warn!(holders = %holders.display(), %error,
                    "cannot prepare the holders' directory; upgrade restarts every terminal")
                })
                .is_ok()
        })
    };
    #[cfg(target_os = "macos")]
    let mut native_releases = Vec::new();
    let (proof, terminals, carried, mut chats, paired_codex) = {
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        state
            .validate_upgrade_capability(&capability, Instant::now())
            .map_err(upgrade_error)?;
        // A receipt is retained so a window that has not saved its replacement
        // can still replay it, which is worth refusing an upgrade for while the
        // window can still act. Nothing ever released a receipt whose window
        // stopped acting, so one discarded card left this daemon unable to
        // checkpoint for the rest of its life, and terminating every hosted
        // session became the only way to install a new build. The receipt is
        // left in place rather than deleted here: the checkpoint can still fail
        // below, and a daemon that keeps running keeps its evidence replayable.
        let now = Instant::now();
        if state
            .chat_handoffs
            .values()
            .any(|receipt| !receipt.unacknowledgeable(now))
        {
            return Err(upgrade_error(
                "A native-to-terminal handoff is not durably acknowledged and cannot be checkpointed",
            ));
        }
        for (chat, receipt) in &state.chat_handoffs {
            tracing::warn!(
                chat = %chat,
                terminal = %receipt.replacement().id,
                "checkpointing past a native-to-terminal handoff no client acknowledged"
            );
        }
        if state.chats.values().any(|record| record.returning_terminal) {
            return Err(upgrade_error(
                "A native-to-terminal replacement is still pending and cannot be checkpointed",
            ));
        }
        // A durable native holder also keeps its paired terminal alive. Its
        // exact environment remains only in the two holders' private memory.
        let carries = |id: &TerminalId, record: &TerminalRecord| {
            holders.is_some() && state.terminal_keeps_running(id, record)
        };
        let carried = state
            .terminals
            .iter()
            .filter(|(id, record)| !record.handle.is_completed() && carries(id, record))
            .map(|(&id, record)| {
                let mut options = record.options.clone();
                options.initially_visible = false;
                Ok(Carried {
                    source: state.descriptor(0, id)?.session,
                    previous_sources: record.upgrade_sources.clone(),
                    relaunches: record.upgrade_relaunches.clone(),
                    options,
                })
            })
            .collect::<Result<Vec<_>, ProtocolError>>()?;
        let terminals = state
            .terminals
            .iter()
            .filter(|(id, record)| !record.handle.is_completed() && !carries(id, record))
            .map(|(&id, record)| {
                if let Some(execution) = &record.execution_environment {
                    validate_terminal_upgrade_environment(&record.session.launch, execution)?;
                }
                Ok((
                    state.descriptor(0, id)?.session,
                    record.handle.clone(),
                    record.options.clone(),
                    record.upgrade_sources.clone(),
                    record.upgrade_relaunches.clone(),
                    record.execution_environment.clone(),
                ))
            })
            .collect::<Result<Vec<_>, ProtocolError>>()?;
        let mut chats = Vec::new();
        let mut paired_codex = BTreeMap::new();
        for (&id, record) in state
            .chats
            .iter()
            .filter(|(_, record)| record.handle.owns_work())
        {
            // Nothing of an ended provider is left to checkpoint: its window
            // restarts the saved conversation, as after any daemon restart.
            if state.provider_ended(id, record) {
                continue;
            }
            if record.handle.is_completed() {
                return Err(upgrade_error(
                    "A native provider stopped but may still hold unconfirmed work and cannot be checkpointed",
                ));
            }
            let mut source = record.session.clone();
            source.native_continuity = record.handle.native_continuity();
            if source.native_continuity.retains_provider() {
                source.launch.session_id = record.handle.confirmed_session_id();
                // This is an issued descriptor, including after a provider
                // changed its thread. Only the separate effective launch below
                // may normalize resume argv for that confirmed identity.
            }
            let mut launch = source.launch.clone();
            launch.session_id = record.handle.confirmed_session_id();
            // An interrupt-driven reset rotates the live conversation past
            // the originally launched resume ID. The confirmed identity is
            // the provider's own report, so record it in the recipe too —
            // otherwise the checkpoint neither validates nor restarts the
            // final conversation.
            super::super::chat::protocol::align_resume_identity(&mut launch)
                .map_err(upgrade_error)?;
            if launch.terminal_recipe().is_none()
                && !matches!(
                    source.native_continuity,
                    crate::chat::NativeContinuity::RetainedClaudeActor { protocol: 2 }
                )
            {
                return Err(upgrade_error(format!(
                    "Native chat {} has no exact resumable conversation; wait for provider initialization or close it explicitly",
                    source.id
                )));
            }
            crate::upgrade::handoff::validate_chat_source(&source, &launch)
                .map_err(|reason| upgrade_error(format!(
                    "Native chat {} cannot migrate: {reason}. Its existing provider remains active.", source.id
                )))?;
            // The successor restarts this conversation from its terminal only
            // if that terminal is checkpointed, which a completed one is not,
            // and is restored first, which it is not for a conversation that
            // owns its Codex listener.
            let hosted_source = !super::chat::owns_codex_listener(&source)
                && state
                    .terminals
                    .get(&source.id)
                    .is_some_and(|terminal| !terminal.handle.is_completed());
            super::chat::validate_upgrade_environment(&launch, hosted_source, &record.handle)
                .map_err(upgrade_error)?;
            let carried = state
                .terminals
                .get(&source.id)
                .is_some_and(|terminal| carries(&source.id, terminal));
            if let Some(selected) = state
                .paired_codex_source(&source, &launch, record, carried, |terminal| {
                    terminal.handle.observe_agent_process()
                })
                .map_err(upgrade_error)?
            {
                paired_codex.insert(source.id, (selected, record.handle.clone()));
            }
            #[cfg(target_os = "macos")]
            if require_continuity && state.releases_codex_server(id, record) {
                native_releases.push(record.handle.clone());
            }
            chats.push(Chat {
                previous_sources: state
                    .upgrade_chats
                    .get(&source.id)
                    .cloned()
                    .unwrap_or_default(),
                source,
                launch,
            });
        }
        (
            (*state.proof).clone(),
            terminals,
            carried,
            chats,
            paired_codex,
        )
    };
    // Exclusive control fences raw client input; it does not stop the PTY
    // parser generating reply frames from later child output. Stop each
    // carried reader losslessly before ACK, then retain the exact reversible
    // cut through commit and emergency preservation. Future output remains
    // unread in the original kernel PTY until its exact successor adopts it.
    let mut prepared_input = Vec::with_capacity(carried.len());
    for terminal in &carried {
        let handle = {
            let state = host.lock().unwrap_or_else(|p| p.into_inner());
            if state.descriptor(0, terminal.source.id)?.session != terminal.source {
                return Err(upgrade_error(
                    "A carried terminal changed before its input could be verified",
                ));
            }
            state.terminals[&terminal.source.id].handle.clone()
        };
        // Input still reaching a terminal's program, or a reply to a query it
        // just made, settles in moments or once it reads. The terminal resumed
        // and every earlier cut rolls back as `prepared_input` drops, so busy
        // asks the update to try again if input arrived since the review.
        prepared_input
            .push(PreparedTerminalInput::prepare(handle).map_err(terminal_preparation_refusal)?);
    }
    let store = discover().map_err(upgrade_error)?;
    unresolved_checkpoint(&store, &proof).map_err(upgrade_error)?;
    store
        .preflight_recovered(&mut chats)
        .map_err(upgrade_error)?;
    let mut frozen = Vec::with_capacity(terminals.len());
    let mut saved = Vec::with_capacity(terminals.len());
    // Every terminal that would refuse the upgrade is reported at once, so the
    // user resolves them in one pass instead of discovering them one retry at
    // a time. Snapshots taken before a blocker is found stay reversible under
    // the control gate, exactly as they do for any other refusal below.
    let mut blockers = Vec::new();
    for (
        mut source,
        handle,
        mut options,
        previous_sources,
        mut relaunches,
        execution_environment,
    ) in terminals
    {
        let snapshot = handle
            .prepare_upgrade()
            .map_err(terminal_preparation_refusal)?;
        let paired = paired_codex.get(&source.id).map(|(selected, native)| {
            let chat = chats
                .iter()
                .find(|chat| chat.source.id == source.id)
                .expect("paired chat collected with source");
            PairedCodex {
                selected,
                native,
                chat,
            }
        });
        let Some((checkpointed, recipe)) = terminal_checkpoint(
            &source,
            &handle,
            &snapshot,
            || handle.observe_agent_process(),
            paired,
            execution_environment.as_ref(),
            &mut relaunches,
            relaunch_agents,
        )?
        else {
            blockers.push(describe_upgrade_blocker(&source));
            continue;
        };
        source = checkpointed;
        if !relaunches.iter().any(|accepted| accepted.source == source) {
            tracing::info!(
                terminal = %source.id,
                program = %recipe.program,
                cwd = %recipe.working_directory.display(),
                active = snapshot.active,
                recovery = crate::upgrade::recovery_plan(&source)
                    .map_or("none", |(_, kind)| kind.label()),
                "upgrade checkpoints a terminal"
            );
        }
        apply_size(&mut options, snapshot.size, snapshot.theme);
        options.initially_visible = false;
        saved.push(Terminal {
            source,
            previous_sources,
            relaunches,
            recipe,
            options,
        });
        frozen.push(snapshot);
    }
    if !blockers.is_empty() {
        return Err(upgrade_error(upgrade_blockers_message(
            &blockers,
            relaunch_agents,
        )));
    }
    let mut checkpoint = Checkpoint::new(proof, saved, carried, chats);
    checkpoint.preserve_carried = require_continuity;
    let counts = (
        (checkpoint.terminals.len() + checkpoint.carried.len()) as u64,
        checkpoint.chats.len() as u64,
    );
    #[cfg(target_os = "macos")]
    for handle in &native_releases {
        handle.verify_update_release().map_err(upgrade_error)?;
    }
    // Previously exited chats are absent from the checkpoint. Make their
    // already-returnable receipts durable while a refusal can still keep
    // this daemon and its open archive files in control.
    let archive = Arc::clone(
        &host
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .exited_queue_archive,
    );
    archive.preserve_on_exit().map_err(|error| {
        upgrade_error(format!(
            "Could not preserve queued chat input: {error}; update was not committed"
        ))
    })?;
    let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
    state
        .validate_upgrade_capability(&capability, Instant::now())
        .map_err(upgrade_error)?;
    let continuing = if require_continuity {
        checkpoint
            .carried
            .iter()
            .map(|terminal| {
                state.terminals.get(&terminal.source.id)
                .filter(|record| record.handle.holder_identity().is_some())
                .map(|record| record.handle.clone())
                .ok_or_else(|| upgrade_error(format!(
                    "Terminal {} has no registered persistent owner; update was not committed",
                    terminal.source.id
                )))
            })
            .collect::<Result<Vec<_>, _>>()?
    } else {
        Vec::new()
    };
    // Failure leaves control enabled and drops reversible pidfd freeze guards.
    store.save(&checkpoint).map_err(upgrade_error)?;
    #[cfg(target_os = "macos")]
    for handle in native_releases {
        handle.commit_update_release();
    }
    state.upgrade = Some(PreparedUpgrade {
        store,
        checkpoint,
        frozen,
        relaunch_agents,
        holders: holders.map(std::path::Path::to_owned),
        continuing,
        prepared_input,
    });
    state.begin_shutdown();
    state.shutdown_capabilities.clear();
    Ok(counts)
}

/// A Codex conversation checkpointed from its own terminal, which the update
/// ends and restarts on the conversation's confirmed thread.
pub(super) struct PairedCodex<'a> {
    /// The Codex process the conversation was confirmed against.
    pub selected: &'a crate::model::agent_recovery::AgentProcess,
    pub native: &'a crate::chat::runtime::Handle,
    pub chat: &'a crate::upgrade::handoff::Chat,
}

/// How the update restarts a terminal it ends, from what `view` found in it:
/// the descriptor the successor restores and the launch that restarts it, or
/// `None` when restarting would lose an active job. Preparing decides this on
/// the terminal's stopped processes; an update's review predicts it on
/// running ones, so the two refuse the same terminals. `current` observes the
/// agent in the terminal's foreground, which only a paired Codex terminal
/// needs.
#[allow(clippy::too_many_arguments)]
pub(super) fn terminal_checkpoint(
    source: &TerminalSession,
    handle: &TerminalHandle,
    view: &impl crate::terminal::UpgradeView,
    current: impl FnOnce() -> Option<crate::model::agent_recovery::AgentProcess>,
    paired: Option<PairedCodex<'_>>,
    execution: Option<&crate::terminal_ipc::ChatExecutionEnvironment>,
    relaunches: &mut Vec<crate::terminal_ipc::UpgradeRelaunch>,
    relaunch_agents: bool,
) -> Result<Option<(TerminalSession, crate::model::LaunchRecipe)>, ProtocolError> {
    let (source, recipe) = if let Some(PairedCodex {
        selected,
        native,
        chat,
    }) = paired
    {
        // Only the still-confirmed attachment can supply execution for
        // the exact terminal descriptor already issued to its chat pane.
        let current = current()
            .ok_or_else(|| upgrade_error("The paired Codex source disappeared before upgrade"))?;
        if native.is_completed() || !native.owns_work() {
            return Err(upgrade_error(
                "The paired Codex source lost its native attachment",
            ));
        }
        // Restarting the agent alone would end whatever else its terminal
        // runs, which nothing authorized.
        if !view.only_agent_tree(current.pid) {
            tracing::info!(
                terminal = %source.id,
                "upgrade blocked by jobs a paired Codex terminal runs beside its agent"
            );
            return Ok(None);
        }
        let recipe = super::chat::paired_upgrade_recipe(
            selected,
            &current,
            &chat.launch,
            native.confirmed_session_id().as_deref(),
        )
        .map_err(upgrade_error)?;
        let source = super::chat::restored_terminal_source(
            chat.source.terminal.as_ref().expect("validated pair"),
            source,
        )
        .map_err(upgrade_error)?;
        (source, recipe)
    } else {
        let mut source = source.clone();
        source.resume_hint = view.hint().map(str::to_owned);
        let Some(recipe) = upgrade_recipe(&source, handle, view, relaunches, relaunch_agents)
            .map_err(upgrade_error)?
        else {
            return Ok(None);
        };
        (source, recipe)
    };
    if let Some(execution) = execution {
        validate_terminal_upgrade_environment(&recipe, execution)?;
    }
    Ok(Some((source, recipe)))
}

/// The launch that restarts a frozen terminal in the next daemon, or `None`
/// when that would lose an active job: a shell recipe alone cannot authorize
/// losing an arbitrary running job, so only an agent's own relaunch, accepted
/// by policy, stands in for one.
fn upgrade_recipe(
    source: &TerminalSession,
    handle: &TerminalHandle,
    snapshot: &impl crate::terminal::UpgradeView,
    relaunches: &mut Vec<crate::terminal_ipc::UpgradeRelaunch>,
    relaunch_agents: bool,
) -> Result<Option<crate::model::LaunchRecipe>, String> {
    let exact = source
        .resume_hint
        .as_deref()
        .and_then(crate::model::agent_recovery::recipe_from_hint);
    if snapshot.active() && exact.is_none() {
        let accepted = relaunch_agents
            .then(|| handle.observe_agent_process())
            .flatten()
            .filter(|agent| snapshot.only_agent_tree(agent.pid))
            .and_then(|agent| upgrade_relaunch(&agent));
        let Some((recipe, kind)) = accepted else {
            tracing::info!(
                terminal = %source.id,
                program = %source.launch.program,
                relaunch_agents,
                "upgrade blocked by an active job without agent identity"
            );
            return Ok(None);
        };
        tracing::info!(
            terminal = %source.id,
            program = %recipe.program,
            cwd = %recipe.working_directory.display(),
            relaunch = kind,
            "upgrade relaunches an agent without exact conversation identity"
        );
        relaunches.push(crate::terminal_ipc::UpgradeRelaunch {
            source: source.clone(),
            recipe,
        });
    }
    crate::upgrade::checkpoint_recipe(source, relaunches).map(Some)
}

/// Refuses `store` holding a checkpoint an earlier update left unresolved,
/// which preparing would overwrite: another daemon's, or one past Prepared.
pub(super) fn unresolved_checkpoint(
    store: &crate::upgrade::handoff::Store,
    proof: &HostSessionProof,
) -> Result<(), String> {
    match store.load()? {
        Some(previous)
            if previous.proof != *proof
                || previous.phase != crate::upgrade::handoff::Phase::Prepared =>
        {
            Err(format!(
                "An unresolved upgrade checkpoint exists at {}; it will not be overwritten",
                store.path.display()
            ))
        }
        _ => Ok(()),
    }
}

/// Refuses an update that keeps its terminals running when their holders
/// have no private directory to wait in for the next daemon.
pub(super) fn preservation_directory_refusal() -> Result<(), String> {
    let holders = holder_directory()?;
    crate::secure_file::prepare_private_directory(&holders).map_err(|error| {
        format!("Cannot prepare terminal preservation: {error}; update was not committed")
    })
}

/// Where carried terminals' holders wait for the next daemon: this daemon's
/// private runtime directory, which the next one shares.
fn holder_directory() -> Result<std::path::PathBuf, String> {
    crate::terminal::holder::directory()
}

fn holder_socket(holders: &std::path::Path, terminal: TerminalId) -> std::path::PathBuf {
    crate::terminal::holder::socket(holders, terminal)
}

/// Provider close must succeed before Ready can authorize another writer.
pub(super) fn finish_upgrade(host: &SharedHost) -> Result<(), String> {
    let Some(PreparedUpgrade {
        store,
        mut checkpoint,
        mut frozen,
        relaunch_agents,
        holders,
        continuing,
        prepared_input,
    }) = host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .upgrade
        .take()
    else {
        return Ok(());
    };
    let require_continuity = checkpoint.preserve_carried;
    let result = (|| {
        // Completed workers have already cached their final screen in their holder.
        // They are not relaunched from the checkpoint, but remain discoverable even
        // if another checkpoint component prevents this replacement from starting.
        let restarting = checkpoint
            .terminals
            .iter()
            .map(|terminal| terminal.source.id)
            .collect::<BTreeSet<_>>();
        let completed = host
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .terminals
            .values()
            .filter(|record| {
                record.handle.is_completed() && !restarting.contains(&record.session.id)
            })
            .map(|record| record.handle.clone())
            .collect::<Vec<_>>();
        for handle in completed {
            handle.preserve_completed_for_restart();
        }
        for terminal in &mut frozen {
            terminal.stop()?;
        }
        let chats = {
            let state = host.lock().unwrap_or_else(|p| p.into_inner());
            checkpoint
                .chats
                .iter()
                .map(|chat| {
                    state
                        .chats
                        .get(&chat.source.id)
                        .map(|record| (record.handle.clone(), record.execution_instance))
                        .ok_or_else(|| {
                            "Checkpoint native provider disappeared during shutdown".to_string()
                        })
                })
                .collect::<Result<Vec<_>, _>>()?
        };
        for (chat, (handle, instance)) in checkpoint.chats.iter_mut().zip(chats) {
            let durable = handle.native_continuity().retains_provider();
            if durable {
                handle.preserve_for_restart()?;
            } else {
                handle.close()?;
            }
            if handle.owns_work() {
                return Err(
                    "Native provider shutdown remains unconfirmed; checkpoint retained".into(),
                );
            }
            super::agent_execution::flush_observations(host, chat.source.id, instance)?;
            if durable {
                // The retained server and every issued alias refer to this exact
                // launch. A terminal resume recipe describes a new server, not
                // the live owner the successor must authenticate.
                if chat.launch.session_id != handle.confirmed_session_id() {
                    return Err("Retained provider changed its confirmed conversation during upgrade; checkpoint retained".into());
                }
            } else {
                chat.launch.session_id = handle.confirmed_session_id();
                chat.launch.recipe = chat.launch.terminal_recipe().ok_or(
                "Closed provider did not retain its exact conversation identity; checkpoint retained",
            )?;
            }
        }
        // Carried last: a holder left waiting by an upgrade that then fails
        // outlives its daemon for nothing, and only the final save follows this.
        if let Some(holders) = &holders {
            let mut stopping = Vec::new();
            carry_terminals(
                host,
                &mut checkpoint,
                &mut stopping,
                relaunch_agents,
                holders,
                require_continuity,
            )?;
            for terminal in &mut stopping {
                terminal.stop()?;
            }
        }
        let handles = host
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .terminals
            .values()
            .map(|record| record.handle.clone())
            .collect::<Vec<_>>();
        for handle in handles {
            if let Err(error) = handle.shutdown()
                && !handle.is_completed()
            {
                return Err(error.to_string());
            }
        }
        checkpoint.phase = crate::upgrade::handoff::Phase::Ready;
        store.save(&checkpoint)
    })();
    if result.is_err() {
        // The outer shutdown tail still calls shutdown() on every handle.
        // Transfer these exact registered owners before returning the failure,
        // including errors before carrying or after the final save. Prepared
        // checkpoint evidence remains on disk for explicit recovery.
        for handle in continuing {
            if let Err(error) = handle.preserve_for_restart() {
                tracing::error!(%error, "could not preserve a confirmed continuing terminal after failed update");
            }
        }
    }
    // Keep every successful cut alive through the complete error-preserve
    // loop above. A transferred worker only acknowledges settlement; dropping
    // this guard can never resurrect it or reopen its input.
    drop(prepared_input);
    result
}

/// Leaves each carried terminal to its holder, to wait for the next daemon.
///
/// The upgrade is past refusing by now, so a terminal that cannot be carried
/// is checkpointed as prepare would have: frozen with the relaunched terminals
/// and restarted by the next daemon, unless that would lose an active job, in
/// which case it ends with this daemon like any terminal did before carrying.
fn carry_terminals(
    host: &SharedHost,
    checkpoint: &mut crate::upgrade::handoff::Checkpoint,
    frozen: &mut Vec<crate::terminal::UpgradeSnapshot>,
    relaunch_agents: bool,
    holders: &std::path::Path,
    require_continuity: bool,
) -> Result<(), String> {
    if checkpoint.carried.is_empty() {
        return Ok(());
    }
    let prepared = crate::secure_file::prepare_private_directory(holders)
        .map_err(|error| format!("prepare {}: {error}", holders.display()));
    let mut carried = Vec::with_capacity(checkpoint.carried.len());
    let prepared_hints = checkpoint
        .carried
        .iter()
        .map(|terminal| (terminal.source.id, terminal.source.resume_hint.clone()))
        .collect::<BTreeMap<_, _>>();
    for mut terminal in std::mem::take(&mut checkpoint.carried) {
        let id = terminal.source.id;
        let Some(handle) = host
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .terminals
            .get(&id)
            .map(|record| record.handle.clone())
        else {
            if require_continuity {
                return Err(format!(
                    "Terminal {id} disappeared during confirmed update; checkpoint retained, no restart authorized"
                ));
            }
            tracing::warn!(terminal = %id, "a terminal to carry ended before the upgrade");
            continue;
        };
        let error = match prepared
            .clone()
            .and_then(|()| handle.carry(holder_socket(holders, id)))
        {
            Ok(state) => {
                tracing::info!(terminal = %id, "upgrade carries a terminal to the next daemon");
                apply_size(&mut terminal.options, state.size, state.theme);
                terminal.source.resume_hint = state.hint;
                carried.push(terminal);
                continue;
            }
            Err(error) => error,
        };
        if require_continuity {
            return Err(format!(
                "Could not carry terminal {id}: {error}. Its exact registered owner and prepared checkpoint were retained; no replacement was launched"
            ));
        }
        // Completion can race the carry, or VT serialization can fail while
        // its process still runs. A registered holder can keep either result
        // without converting ownership into permission to execute a recipe.
        if crate::daemon::holder_registry::recovery_candidate(
            &holder_socket(holders, id),
            crate::daemon::holder_registry::Kind::Terminal,
        )
        .ok()
        .flatten()
        .is_some_and(|record| {
            handle.holder_identity() == Some(&record) && record.holder.is_current()
        }) && handle.preserve_for_restart().is_ok()
        {
            tracing::warn!(terminal = %id, %error,
                "upgrade preserves the registered holder without a new parser snapshot");
            carried.push(terminal);
            continue;
        }
        let fallback = handle
            .prepare_upgrade()
            .map_err(|error| error.to_string())
            .and_then(|snapshot| {
                let mut source = terminal.source.clone();
                source.resume_hint.clone_from(&snapshot.hint);
                let mut relaunches = terminal.relaunches.clone();
                Ok(upgrade_recipe(
                    &source,
                    &handle,
                    &snapshot,
                    &mut relaunches,
                    relaunch_agents,
                )?
                .map(|recipe| (source, relaunches, recipe, snapshot)))
            });
        match fallback {
            Ok(Some((source, relaunches, recipe, snapshot))) => {
                tracing::warn!(terminal = %id, %error, program = %recipe.program,
                    "upgrade could not carry a terminal; the next daemon restarts it");
                let mut options = terminal.options;
                apply_size(&mut options, snapshot.size, snapshot.theme);
                checkpoint
                    .terminals
                    .push(crate::upgrade::handoff::Terminal {
                        source,
                        previous_sources: terminal.previous_sources,
                        relaunches,
                        recipe,
                        options,
                    });
                frozen.push(snapshot);
            }
            Ok(None) => tracing::warn!(terminal = %id, %error,
                "upgrade could not carry a terminal whose active job a restart would lose; it ends with this daemon"),
            Err(unrestartable) => tracing::warn!(terminal = %id, %error, %unrestartable,
                "upgrade could neither carry nor safely restart a terminal; it ends with this daemon"),
        }
    }
    checkpoint.carried = carried;
    // An agent can have moved to another conversation since prepare; one that
    // another writer claims would make the checkpoint unsaveable, and so
    // strand every carried terminal. Its restart then relies on what prepare saw.
    if let Err(error) = checkpoint.validate() {
        tracing::warn!(%error, "keeping the conversations prepare observed for carried terminals");
        for terminal in &mut checkpoint.carried {
            terminal.source.resume_hint = prepared_hints[&terminal.source.id].clone();
        }
    }
    Ok(())
}

fn apply_size(
    options: &mut TerminalSpawnOptions,
    size: crate::terminal::TerminalSize,
    theme: crate::terminal::TerminalTheme,
) {
    options.columns = size.columns;
    options.rows = size.rows;
    options.cell_width_px = size.cell_width_px;
    options.cell_height_px = size.cell_height_px;
    options.theme = theme;
}

/// Runs while HostLease is held, before accepting clients on the public listener.
/// Acknowledged updates defer checkpoint retirement until Ready proof is durable.
pub(super) fn restore_upgrade_with_digest(
    host: &SharedHost,
    processes: &std::path::Path,
    expected_digest: Option<&str>,
) -> Result<RestoredUpgrade, String> {
    let store = crate::upgrade::handoff::Store::discover()?;
    let checkpoint = store.load_for_restore_with_digest(expected_digest)?;
    let mut restored = restore_upgrade_checkpoint(
        host,
        store,
        checkpoint,
        processes,
        holder_directory().ok().as_deref(),
        expected_digest.is_none(),
    )?;
    if expected_digest.is_none() {
        restored.finish(host)?;
    }
    Ok(restored)
}

#[cfg(test)]
pub(super) fn restore_upgrade(host: &SharedHost) -> Result<Vec<TerminalId>, String> {
    Ok(restore_upgrade_with_digest(host, std::path::Path::new("/proc"), None)?.unattached)
}

/// Lifecycle fixtures inspect real kernel data for their owned process roster
/// and prove provider retirement without unrelated protected host processes.
#[cfg(all(test, target_os = "linux"))]
pub(in crate::host) fn restore_upgrade_with_process_fixture(
    host: &SharedHost,
    processes: &std::path::Path,
) -> Result<Vec<TerminalId>, String> {
    Ok(restore_upgrade_with_digest(host, processes, None)?.unattached)
}

/// An acknowledged incomplete update authorizes attaching its original holder
/// only. In particular, missing holders never fall back to a launch recipe.
pub(in crate::host) fn adopt_prepared_terminal(
    host: &SharedHost,
    terminal: &crate::upgrade::handoff::Carried,
) -> bool {
    adopt_carried_terminal(
        host,
        terminal,
        holder_directory().ok().as_deref(),
        std::path::Path::new("/proc"),
        false,
    )
}

/// A holder's private record is discovery only. The live holder must return
/// matching process evidence and the previous daemon's issued lineage before
/// its PTY may be attached; a matching numeric terminal ID alone is insufficient.
/// Called only after the terminal holder authenticated these descriptors and
/// the restored worker was installed. A console keeps Chat authority until its
/// native holder installs the exact paired successor.
fn restore_terminal_execution_authority(
    host: &SharedHost,
    source: &TerminalSession,
    previous: &[TerminalSession],
) -> Result<(), String> {
    use crate::agent_execution::HostedSession;
    // Without the shared model the daemon hosts the terminal and nothing can
    // dispatch to it. Its agent stays on the previous descriptor, so a later
    // prompt is refused, as for a relaunch whose authority could not move.
    let Ok(registry) = super::agent_execution::registry(host) else {
        #[cfg(target_os = "linux")]
        {
            let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
            if state.workspace_reopening
                && let Some(record) = state.terminals.get(&source.id)
            {
                let worker = record.handle.clone();
                state.workspace_deferred_terminals.insert(
                    source.id,
                    DeferredTerminalAuthority {
                        worker,
                        source: source.clone(),
                        previous: previous.to_vec(),
                    },
                );
            }
        }
        return Ok(());
    };
    let authority = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .retained_agent_authority_source(source.id)?;
    if !matches!(authority, Some(HostedSession::Terminal(_))) {
        return Ok(());
    }
    let successor = host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .descriptor(0, source.id)
        .map_err(|error| error.message)?
        .session;
    let mut retained = Vec::new();
    for source in previous.iter().chain(std::iter::once(source)) {
        retained.push(HostedSession::Terminal(source.clone()));
        if let Some(proof) = source.continuity.live_proof() {
            // Holder discovery records detached ownership. Capability issuance
            // used the same process proof while it was attached to the daemon.
            let mut attached = source.clone();
            attached.continuity = TerminalContinuity::Live {
                host_session_id: proof.host_session_id,
                boot_id: proof.boot_id,
                host_incarnation: proof.host_incarnation,
            };
            retained.push(HostedSession::Terminal(attached.clone()));
            attached.resume_hint =
                crate::model::agent_recovery::observed_hint_from_launch(&attached.launch);
            retained.push(HostedSession::Terminal(attached));
        }
    }
    registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .adopt_authenticated_agent_session(&retained, &HostedSession::Terminal(successor))?;
    Ok(())
}

#[cfg(target_os = "linux")]
pub(super) fn reconcile_reopened_terminal_authority(host: &SharedHost) -> Result<(), String> {
    let (gate, publications) = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        let publications = state
            .publication_pending
            .iter()
            .filter(|(_, pending)| pending.deferred_workspace)
            .filter_map(|(&id, pending)| {
                let record = state.terminals.get(&id)?;
                Some((id, pending.handle.clone(), record.options.clone()))
            })
            .collect::<Vec<_>>();
        if state.is_shutting_down()
            || (state.workspace_deferred_terminals.is_empty() && publications.is_empty())
        {
            return Ok(());
        }
        (Arc::clone(&state.control_gate), publications)
    };
    let Some(_admission) = gate.try_shared() else {
        return Err("Control admission is busy while reopening terminal authority".into());
    };
    let mut failure = None;
    for (id, worker, options) in publications {
        if let Err(error) = publish_installed_terminal(host, None, id, &worker, &options) {
            match error.code {
                ProtocolErrorCode::TerminalNotFound => (),
                ProtocolErrorCode::ViewConflict => {
                    // This saved binding was removed or superseded. Retrying
                    // its old generation would block current pane edits.
                    let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
                    if state.publication_pending.get(&id).is_some_and(|pending| {
                        pending.deferred_workspace && pending.handle.same_worker(&worker)
                    }) {
                        state.publication_pending.remove(&id);
                    }
                    tracing::warn!(%id, "the carried terminal's previous workspace binding changed before publication");
                }
                _ => {
                    failure.get_or_insert(error.message);
                }
            }
        }
    }
    let pending = std::mem::take(
        &mut host
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .workspace_deferred_terminals,
    );
    for (id, authority) in pending {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        if state.is_shutting_down() || crate::daemon::termination_requested() {
            break;
        }
        let current = state.terminals.get(&id).is_some_and(|record| {
            record.handle.same_worker(&authority.worker) && !record.handle.is_completed()
        });
        drop(state);
        if current
            && let Err(error) =
                restore_terminal_execution_authority(host, &authority.source, &authority.previous)
        {
            let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
            state.workspace_deferred_terminals.insert(id, authority);
            failure.get_or_insert(error);
        }
    }
    failure.map_or(Ok(()), Err)
}

/// An agent row names the exact descriptor its provider was issued, and
/// dispatch refuses any other. A relaunched provider has a new descriptor under
/// the same ID, so move the agent, its console and its delegated authority to
/// it. Only the previous daemons' checkpointed sources are lineage. The agent
/// recorded one either as issued or after its provider confirmed the
/// conversation, and before any console was paired with it: a console is
/// recorded beside the agent's session, not in it.
///
/// A refusal leaves the agent on its previous descriptor, so its next prompt is
/// refused rather than delivered to an unproved process. It does not fail the
/// restore: the conversation itself was relaunched and confirmed, and windows
/// still resolve it through the upgrade aliases.
fn restore_relaunched_execution_authority(
    host: &SharedHost,
    recovered: Option<&crate::upgrade::handoff::RecoveredChats>,
    id: TerminalId,
) {
    let (registry, successor, mut sources) = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        let (Some(registry), Some(record), Some(sources)) = (
            state.execution_registry.clone(),
            state.chats.get(&id),
            state.upgrade_chats.get(&id),
        ) else {
            return;
        };
        (registry, record.session.clone(), sources.clone())
    };
    let mut registry = registry.lock().unwrap_or_else(|p| p.into_inner());
    let adopted = (|| {
        if let Some(recovered) = recovered {
            use crate::agent_execution::HostedSession;
            let mut saved = registry.retained_agent_sources(id)?;
            if !saved.is_empty()
                && let Some(pane) = registry.chat_pane_descriptor(id)?
            {
                saved.push(HostedSession::Chat(pane));
            }
            for saved in saved {
                if let HostedSession::Chat(source) = saved {
                    sources.extend(recovered.sources_for_agent(&source, &successor)?);
                }
            }
        }
        adopt_relaunched_agent(&mut registry, &sources, successor)
    })();
    if let Err(reason) = adopted {
        tracing::warn!(session = %id, %reason,
            "relaunched conversation was restored, but its agent could not be moved to the new provider; the agent keeps its previous descriptor and refuses new prompts");
    }
}

fn adopt_relaunched_agent(
    registry: &mut super::model::Registry,
    sources: &[crate::upgrade::handoff::ChatSource],
    successor: crate::chat::Session,
) -> Result<bool, String> {
    use crate::agent_execution::HostedSession;
    let mut retained = Vec::new();
    for saved in sources {
        let mut confirmed = saved.source.clone();
        confirmed.launch.session_id = saved.launch.session_id.clone();
        for issued in [saved.source.clone(), confirmed] {
            if issued.terminal.is_some() {
                let mut unpaired = issued.clone();
                unpaired.terminal = None;
                retained.push(HostedSession::Chat(unpaired));
            }
            retained.push(HostedSession::Chat(issued));
        }
    }
    // This daemon issued the fresh capability before a paired terminal had
    // been restored or a new Claude helper had committed installation.
    if let Some(HostedSession::Chat(started)) =
        registry.retained_agent_authority_source(successor.id)?
        && started.proof == successor.proof
        && (started.native_continuity == successor.native_continuity
            || (started.native_continuity == crate::chat::NativeContinuity::ReconnectOnly
                && matches!(
                    successor.native_continuity,
                    crate::chat::NativeContinuity::RetainedClaudeActor { protocol: 2 }
                )))
        && (crate::chat::Session {
            terminal: successor.terminal.clone(),
            native_continuity: successor.native_continuity.clone(),
            ..started.clone()
        }) == successor
    {
        retained.push(HostedSession::Chat(started));
    }
    registry.adopt_authenticated_agent_session(&retained, &HostedSession::Chat(successor))
}

pub(super) fn restore_orphaned_holders(host: &SharedHost) -> Result<(), String> {
    restore_orphaned_holders_preserving(host, &Default::default())
}

/// A settled recovery can pause a console's chat while keeping its terminal.
/// Those historical IDs remain eligible only for fresh holder authentication;
/// the ordinary orphan route below never falls back to executing a recipe.
pub(super) fn restore_orphaned_holders_preserving(
    host: &SharedHost,
    preserved: &std::collections::BTreeSet<TerminalId>,
) -> Result<(), String> {
    let directory = crate::terminal::holder::directory()?;
    let proof = host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .proof()
        .clone();
    let records = crate::daemon::holder_registry::recovery_candidates(
        &directory,
        &proof.boot_id,
        crate::daemon::holder_registry::Kind::Terminal,
    )?;
    let stopped = crate::upgrade::floor::load()?;
    for record in records {
        if stopped.blocks_terminal(record.terminal) && !preserved.contains(&record.terminal) {
            continue;
        }
        if crate::daemon::termination_requested() {
            break;
        }
        if host
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .terminals
            .contains_key(&record.terminal)
        {
            continue;
        }
        let socket = crate::terminal::holder::socket(&directory, record.terminal);
        // What the adopted worker inherits, until it is recorded on it.
        let mut unrecorded = None;
        let restored = (|| {
            let (recovery, screen_lost) =
                crate::terminal::inspect_holder(&socket, &record, &proof)?;
            let mut session = recovery.source.clone();
            session.continuity = TerminalContinuity::RelaunchAvailable {
                recipe: session.launch.clone(),
                last_exit: None,
            };
            unrecorded = Some((recovery.clone(), screen_lost));
            start_terminal_view(
                host,
                0,
                session,
                recovery.options.clone(),
                recovery.execution_environment.clone(),
                false,
                Some(socket.clone()),
                Some(recovery),
            )
            .map_err(|error| error.message)?;
            let (recovery, screen_lost) = unrecorded.take().expect("inherited before starting");
            host.lock()
                .unwrap_or_else(|p| p.into_inner())
                .record_adopted_original(
                    &recovery,
                    screen_lost,
                    recovery.source.resume_hint.as_deref(),
                )
                .map_err(|error| error.message)?;
            restore_terminal_execution_authority(
                host,
                &recovery.source,
                &recovery.previous_sources,
            )?;
            Ok::<_, String>(())
        })();
        if let Err(error) = restored {
            let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
            // A failed source publication returns before the inheritance is
            // recorded. Record it on the worker this attempt installed, live
            // or already completed, so it keeps the lineage and recovery facts
            // of an original whose later restoration failed. Recording it
            // also releases client 0.
            let inherited = match unrecorded.take() {
                Some((recovery, screen_lost)) if state.terminals.contains_key(&record.terminal) => {
                    Some(state.record_adopted_original(
                        &recovery,
                        screen_lost,
                        recovery.source.resume_hint.as_deref(),
                    ))
                }
                _ => None,
            };
            if state
                .terminals
                .get(&record.terminal)
                .is_some_and(|terminal| !terminal.handle.is_completed())
            {
                // Adoption may already have committed and activated the
                // reader before lineage/Registry restoration failed. Keep that
                // exact live owner and forbid automatic execution; this does
                // not claim its already-active prefix is still unparsed.
                let mut message = format!(
                    "Orphan terminal {} retained its original owner after restore failed: {error}",
                    record.terminal
                );
                // Restoration starts the view attached. With nothing left to
                // record, release client 0 directly. If the worker refuses the
                // visibility change, detach keeps client 0 attached.
                let released = inherited.unwrap_or_else(|| state.detach(0, record.terminal));
                if let Err(detach) = released {
                    tracing::warn!(terminal = %record.terminal, error = %detach.message, "failed orphan restore could not release its client 0 attachment");
                    message.push_str(&format!(
                        "; restoration could not release its attachment: {}",
                        detach.message
                    ));
                }
                state.retain_startup_recovery(message.clone());
                tracing::warn!(terminal = %record.terminal, %error, "orphan adoption retained original ownership; recovery-only startup required");
                return Err(message);
            }
            if let Some(Err(lineage)) = inherited {
                tracing::warn!(terminal = %record.terminal, error = %lineage.message,
                    "completed orphan could not record its lineage");
            }
            drop(state);
            tracing::warn!(terminal = %record.terminal, %error, "could not adopt orphaned terminal; preserved its holder");
        }
    }
    Ok(())
}

/// Sentinel restore failure for an operator-requested stop; see
/// [`restore_upgrade_from`].
const RESTORE_TERMINATED: &str = "daemon termination was requested during upgrade restore";

/// The one path that restores a checkpointed chat. Each chat takes exactly
/// one: a second attempt on a retained conversation finds the actor the first
/// attempt reattached and refuses it, failing the whole restore.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ChatRestore {
    /// A managed Codex CLI, whose thread server must exist before its TUI.
    CodexListener,
    /// A provider that outlived the previous daemon. It is reattached, and a
    /// refusal is that conversation's problem alone; it is never relaunched.
    Retained,
    /// Relaunched from its checkpointed launch once carried terminals return.
    Relaunch,
}

impl ChatRestore {
    fn of(chat: &crate::upgrade::handoff::Chat) -> Self {
        if chat.source.native_continuity.retains_provider() {
            Self::Retained
        } else if super::chat::owns_codex_listener(&chat.source) {
            Self::CodexListener
        } else {
            Self::Relaunch
        }
    }
}

/// Leave a proved-stopped conversation without a saved pane for its next
/// prompt. Run this only after Ready and the former writer have been checked.
fn defer_idle_upgrade_restart(
    host: &SharedHost,
    saved: &crate::upgrade::handoff::Chat,
    candidate_authors: &BTreeSet<String>,
) -> Result<bool, String> {
    use crate::agent_execution::{HostedSession, Lineage};
    use crate::upgrade::handoff::{ChatSource, issued_chat_source_matches};

    let id = saved.source.id;
    if saved.source.terminal.is_some() {
        return Ok(false);
    }
    let Ok(registry) = super::agent_execution::registry(host) else {
        return Ok(false);
    };
    let mut store = registry.lock().unwrap_or_else(|p| p.into_inner());
    let agent = store.agent_for_session(id)?;
    let source = match &agent {
        Some(agent) if !agent.closed && agent.console.is_none() => match &agent.session {
            Some(HostedSession::Chat(bound))
                if bound.launch.session_id.is_some()
                    && bound.launch.session_id == saved.launch.session_id =>
            {
                bound
            }
            _ => return Ok(false),
        },
        None if saved.launch.session_id.is_some() => &saved.source,
        _ => return Ok(false),
    };
    let lineage = store.session_lineage(id)?.unwrap_or(Lineage(id));
    if candidate_authors.contains(&lineage.to_string())
        || !store.chat_placement(id)?.panes.is_empty()
        || (agent.is_none() && store.lineage_agent(lineage)?.is_some())
    {
        return Ok(false);
    }
    let issued = ChatSource {
        source: saved.source.clone(),
        launch: saved.launch.clone(),
    };
    if !issued_chat_source_matches(&issued, source)
        || super::chat::capacity::owes_nothing(
            &store,
            id,
            &store.pending_message_lineages_including_exact()?,
        ) != Ok(agent.as_ref().map(|agent| agent.id))
        || super::chat::has_native_owner(source).map_err(|error| error.message)?
    {
        return Ok(false);
    }
    if agent.is_some() {
        // Keep the agent and its conversation address so a prompt can reopen
        // the exact saved source even if another daemon takes over.
        store.stop_agent_process(
            &HostedSession::Chat(source.clone()),
            super::agent_execution::now(),
        )?;
    }
    Ok(true)
}

/// Restarts one conversation the previous daemon stopped for the update.
///
/// Its provider was stopped before the checkpoint became Ready, so a restart
/// that fails is that conversation's problem alone, as a refused reattachment
/// is for a retained one: what this restart started is positively stopped, the
/// conversation is recorded for its pane to reopen, and the rest of the update
/// is restored. Only a stop that cannot be proved, or a daemon asked to stop,
/// fails the whole restore, since then something of it may still run.
fn restart_or_stop(
    host: &SharedHost,
    chat: &crate::upgrade::handoff::Chat,
    unattached: &mut Vec<crate::upgrade::handoff::UnattachedChat>,
    queue_budget: &crate::chat::runtime::UpgradeRestoreQueueBudget,
    candidate_authors: Option<&BTreeSet<String>>,
) -> Result<(), String> {
    match candidate_authors.map(|authors| defer_idle_upgrade_restart(host, chat, authors)) {
        Some(Ok(true)) => {
            tracing::info!(session = %chat.source.id, "left a stopped provider for its next prompt");
            return Ok(());
        }
        None | Some(Ok(false)) => {}
        Some(Err(error)) => {
            tracing::warn!(session = %chat.source.id, %error, "could not defer an idle provider restart");
        }
    }
    // A debug fixture's stand-in for a restart that fails: nothing starts,
    // and the conversation is stopped and recorded as a failed one is.
    #[cfg(debug_assertions)]
    let injected = super::fixture_startup_recovery::stopped().map(str::to_owned);
    #[cfg(not(debug_assertions))]
    let injected: Option<String> = None;
    let restarted = match injected {
        Some(reason) => Err(reason),
        None => super::chat::restore_upgrade_with_queue_budget(host, chat, queue_budget),
    };
    let Err(reason) = restarted else {
        return Ok(());
    };
    if crate::daemon::termination_requested() {
        return Err(RESTORE_TERMINATED.to_owned());
    }
    super::chat::stop_failed_upgrade_restore(host, chat, false).map_err(|stop| {
        format!("{reason}; stopping that restart could not be confirmed: {stop}")
    })?;
    tracing::warn!(session = %chat.source.id, %reason,
        "a conversation the update stopped could not be restarted; its restart was stopped, nothing was resent, and the rest of the update was restored");
    unattached.push(crate::upgrade::handoff::UnattachedChat::stopped(
        chat.clone(),
        reason,
    ));
    Ok(())
}

#[cfg(test)]
fn restore_upgrade_from(
    host: &SharedHost,
    store: crate::upgrade::handoff::Store,
    proc_root: &std::path::Path,
    holders: Option<&std::path::Path>,
) -> Result<Vec<TerminalId>, String> {
    let checkpoint = store.load_for_restore_with_digest(None)?;
    let mut restored =
        restore_upgrade_checkpoint(host, store, checkpoint, proc_root, holders, true)?;
    restored.finish(host)?;
    Ok(restored.unattached)
}

#[derive(Default)]
pub(super) struct RestoredUpgrade {
    /// Startup must avoid immediately retrying these native conversations.
    pub(super) unattached: Vec<TerminalId>,
    finalization: Option<RestoreFinalization>,
}

struct RestoreFinalization {
    store: Arc<crate::upgrade::handoff::Store>,
    interrupted_setups: bool,
    #[cfg(target_os = "macos")]
    restoring_digest: Option<String>,
}

impl RestoredUpgrade {
    #[cfg(target_os = "macos")]
    pub(super) fn claimed_checkpoint(&self) -> bool {
        self.finalization.is_some()
    }

    #[cfg(target_os = "macos")]
    pub(super) fn checkpoint_digest_for_removal(&self) -> Option<&str> {
        self.finalization
            .as_ref()
            .filter(|finalization| !finalization.interrupted_setups)
            .and_then(|finalization| finalization.restoring_digest.as_deref())
    }

    #[cfg(target_os = "macos")]
    pub(super) fn finish_archived_locked(&mut self, state: &mut HostState) {
        self.finalization.take();
        state.retained_startup_checkpoint.take();
    }

    pub(super) fn finish(&mut self, host: &SharedHost) -> Result<(), String> {
        self.finish_locked(&mut host.lock().unwrap_or_else(|p| p.into_inner()))
    }

    pub(super) fn finish_locked(&mut self, state: &mut HostState) -> Result<(), String> {
        let Some(finalization) = self.finalization.take() else {
            return Ok(());
        };
        let store = &finalization.store;
        let result = if finalization.interrupted_setups {
            store.archive_interrupted_setup().map(|evidence| {
                tracing::warn!(evidence = %evidence.display(),
                    "Interrupted worktree setup requires explicit review; its checkpoint was preserved and other sessions were restored");
            })
        } else {
            store.remove()
        };
        if let Err(error) = result {
            let message = format!(
                "Upgrade restore finalization failed while retaining its original owners: {error}"
            );
            state.retain_startup_recovery(message.clone());
            return Err(message);
        }
        state.retained_startup_checkpoint.take();
        Ok(())
    }
}

#[cfg(target_os = "macos")]
struct ParkedUpdate {
    expected: BTreeSet<TerminalId>,
    promotions: BTreeMap<TerminalId, crate::terminal::ParkedTerminalPromotion>,
}

#[cfg(target_os = "macos")]
impl HostState {
    pub(super) fn has_parked_update(&self) -> bool {
        self.parked_update.is_some()
    }

    fn parks_update_terminal(&self, id: TerminalId) -> bool {
        self.parked_update
            .as_ref()
            .is_some_and(|update| update.expected.contains(&id))
    }

    pub(super) fn parked_update_inventory(&self) -> Result<Vec<TerminalDescriptor>, String> {
        let update = self
            .parked_update
            .as_ref()
            .ok_or("No carried terminal update is staged")?;
        if self.terminals.len() != update.expected.len()
            || update.promotions.len() != update.expected.len()
            || !self.chats.is_empty()
        {
            return Err("The staged update did not hold exactly the reviewed terminals".into());
        }
        update
            .expected
            .iter()
            .map(|id| {
                let record = self
                    .terminals
                    .get(id)
                    .ok_or_else(|| format!("Terminal {id} was not parked"))?;
                if !record.handle.is_parked_for_update()
                    || !record
                        .handle
                        .holder_identity()
                        .is_some_and(|holder| holder.holder.is_current())
                {
                    return Err(format!(
                        "Terminal {id} no longer has its original live holder"
                    ));
                }
                self.descriptor_with_lineage(0, *id)
                    .map_err(|error| error.message)
            })
            .collect()
    }

    pub(super) fn grant_parked_update(&mut self) -> Result<(), String> {
        let update = self
            .parked_update
            .as_mut()
            .ok_or("No carried terminal update is staged")?;
        for (id, promotion) in &mut update.promotions {
            promotion
                .grant()
                .map_err(|error| format!("Terminal {id}: {error}"))?;
        }
        Ok(())
    }

    pub(super) fn parked_update_promotions_confirmed(&mut self) -> Result<bool, String> {
        let update = self
            .parked_update
            .as_mut()
            .ok_or("No carried terminal update is staged")?;
        let mut settled = Vec::new();
        for (id, promotion) in &update.promotions {
            if promotion
                .outcome()
                .map_err(|error| format!("Terminal {id}: {error}"))?
                .is_some()
            {
                settled.push(*id);
            }
        }
        for id in settled {
            update.promotions.remove(&id);
        }
        Ok(update.promotions.is_empty())
    }

    pub(super) fn parked_terminal_results(&self) -> Result<Option<BTreeSet<TerminalId>>, String> {
        let update = self
            .parked_update
            .as_ref()
            .ok_or("No carried terminal update is staged")?;
        let mut completed = BTreeSet::new();
        for id in &update.expected {
            let record = self
                .terminals
                .get(id)
                .ok_or_else(|| format!("Terminal {id} disappeared after promotion"))?;
            if !record
                .handle
                .holder_identity()
                .is_some_and(|holder| holder.holder.is_current())
            {
                return Err(format!("Terminal {id} lost its original holder"));
            }
            if record.handle.startup_unresolved() {
                return Err(format!("Terminal {id} did not confirm promotion"));
            }
            if record.handle.is_completed() {
                if !record.handle.retained_original_result() {
                    return Err(format!(
                        "Terminal {id} could not confirm its original final screen"
                    ));
                }
                completed.insert(*id);
            } else if record.handle.original_root_exited().map_err(|error| {
                format!("Terminal {id} could not verify its original root: {error}")
            })? {
                return Ok(None);
            }
        }
        Ok(Some(completed))
    }

    pub(super) fn retained_terminal_results(&self) -> BTreeSet<TerminalId> {
        self.terminals
            .iter()
            .filter_map(|(id, record)| record.handle.retained_original_result().then_some(*id))
            .collect()
    }

    pub(super) fn end_parked_update(&mut self) {
        self.parked_update.take();
    }
}

/// Park the acknowledged holders under the inherited runtime lease. The
/// checkpoint stays Ready on disk until the selected daemon finishes.
#[cfg(target_os = "macos")]
pub(super) fn stage_installed_carried_terminals(
    host: &SharedHost,
    store: crate::upgrade::handoff::Store,
    checkpoint: &crate::upgrade::handoff::Checkpoint,
) -> Result<Option<RestoredUpgrade>, String> {
    use crate::daemon::holder_registry::{self as registry, Kind};
    let holders = holder_directory()?;
    let expected = checkpoint
        .carried
        .iter()
        .map(|terminal| terminal.source.id)
        .collect();
    let records = registry::observe_update_roster(Kind::Terminal, &checkpoint.proof.boot_id)
        .map_err(|error| error.to_string())?;
    let actual = records
        .iter()
        .map(|record| record.terminal)
        .collect::<BTreeSet<_>>();
    let proof = host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .proof()
        .clone();
    if expected != actual || !parked_native_roster_matches(checkpoint, &proof)? {
        return Ok(None);
    }
    for record in records {
        let socket = registry::socket(&holders, record.terminal);
        if !crate::terminal::holder_protects_replay(&socket, &record, &proof)? {
            return Ok(None);
        }
    }
    if crate::daemon::termination_requested() {
        return Err(RESTORE_TERMINATED.to_owned());
    }
    let store = Arc::new(store);
    {
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        state.enable_holder_recovery();
        state.parked_update = Some(ParkedUpdate {
            expected,
            promotions: BTreeMap::new(),
        });
        state.retained_startup_checkpoint = Some(checkpoint.clone());
        state.upgrade_evidence = Some(store.clone());
    }
    for terminal in &checkpoint.carried {
        if crate::daemon::termination_requested() {
            return Err(RESTORE_TERMINATED.to_owned());
        }
        if !adopt_carried_terminal(
            host,
            terminal,
            Some(&holders),
            std::path::Path::new("/proc"),
            false,
        ) {
            return Err(format!(
                "The original holder for terminal {} could not be parked",
                terminal.source.id
            ));
        }
        if let Some(error) = host
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .startup_recovery()
        {
            return Err(error.to_owned());
        }
    }
    Ok(Some(RestoredUpgrade {
        unattached: Vec::new(),
        finalization: Some(RestoreFinalization {
            store,
            interrupted_setups: false,
            restoring_digest: None,
        }),
    }))
}

#[cfg(target_os = "macos")]
pub(super) fn parked_native_roster_matches(
    checkpoint: &crate::upgrade::handoff::Checkpoint,
    proof: &HostSessionProof,
) -> Result<bool, String> {
    use crate::daemon::holder_registry::{self as registry, Kind};
    let native = registry::observe_update_roster(Kind::Native, &checkpoint.proof.boot_id)
        .map_err(|error| error.to_string())?;
    if native.len() != checkpoint.chats.len() {
        return Ok(false);
    }
    for record in native {
        let Some(chat) = checkpoint
            .chats
            .iter()
            .find(|chat| chat.source.id == record.terminal)
        else {
            return Ok(false);
        };
        let (held, exited) = crate::chat::native_holder::inspect_sources(
            &record,
            proof,
            std::slice::from_ref(&chat.source),
        )?;
        if exited
            || held.confirmed_thread != chat.source.launch.session_id
            || !held
                .server_process
                .as_ref()
                .is_some_and(|server| server.is_current())
            || !held.recognizes(&chat.source)
        {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Once the selected successor acknowledges every original terminal, publish
/// its model sources and move durable execution authority to those owners.
#[cfg(target_os = "macos")]
pub(super) fn finish_installed_carried_terminals(host: &SharedHost) -> Result<(), String> {
    let publications = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        let update = state
            .parked_update
            .as_ref()
            .ok_or("No carried terminal update is staged")?;
        update
            .expected
            .iter()
            .map(|id| {
                let record = state
                    .terminals
                    .get(id)
                    .ok_or_else(|| format!("Terminal {id} disappeared after promotion"))?;
                if (record.handle.is_completed() && !record.handle.retained_original_result())
                    || record.handle.startup_unresolved()
                    || !record
                        .handle
                        .holder_identity()
                        .is_some_and(|holder| holder.holder.is_current())
                {
                    return Err(format!(
                        "Terminal {id} did not prove live original custody after promotion"
                    ));
                }
                let (source, previous) = record
                    .upgrade_sources
                    .split_last()
                    .ok_or_else(|| format!("Terminal {id} has no original lineage"))?;
                Ok((
                    *id,
                    record.handle.clone(),
                    record.options.clone(),
                    source.clone(),
                    previous.to_vec(),
                ))
            })
            .collect::<Result<Vec<_>, String>>()?
    };
    for (id, handle, options, source, previous) in publications {
        publish_installed_terminal(host, None, id, &handle, &options)
            .map_err(|error| error.message)?;
        if handle
            .holder_identity()
            .is_some_and(|record| record.root.is_current())
        {
            restore_terminal_execution_authority(host, &source, &previous)?;
        }
    }
    Ok(())
}

/// Stop starting checkpointed processes as soon as termination is requested.
/// On graceful abort `close_failed_restore` closes replacements already started
/// and returns the checkpoint to Ready. Hard interruption leaves Restoring
/// evidence, which never authorizes automatic replay of native sessions.
fn restore_upgrade_checkpoint(
    host: &SharedHost,
    store: crate::upgrade::handoff::Store,
    checkpoint: Option<(crate::upgrade::handoff::Checkpoint, String)>,
    proc_root: &std::path::Path,
    holders: Option<&std::path::Path>,
    allow_idle_deferral: bool,
) -> Result<RestoredUpgrade, String> {
    use crate::upgrade::{
        ensure_no_surviving_process,
        handoff::{Phase, UnattachedChat},
    };
    let store = Arc::new(store);
    host.lock()
        .unwrap_or_else(|p| p.into_inner())
        .upgrade_evidence = None;
    forget_departed_unattached(&store);
    // Reattachment and close retire unattached evidence only once published
    // here. A chat reattached mid-restore is retired with the restore's own
    // record instead, so a failed restore never loses an earlier entry.
    let publish = || {
        host.lock()
            .unwrap_or_else(|p| p.into_inner())
            .upgrade_evidence = Some(store.clone());
    };
    let Some((mut checkpoint, saved_digest)) = checkpoint else {
        publish();
        return Ok(RestoredUpgrade::default());
    };
    if checkpoint
        .chats
        .iter()
        .any(|chat| ChatRestore::of(chat) != ChatRestore::Retained)
    {
        checkpoint.require_ready().map_err(|error| format!(
            "{error}. Evidence: {}. After inspecting the exact provider conversations, `cagents daemon abandon-upgrade --yes` archives this checkpoint and permits an empty daemon start; native sessions then require explicit manual recovery",
            store.path.display()
        ))?;
    }
    for terminal in &checkpoint.terminals {
        ensure_no_surviving_process(&terminal.source, std::process::id(), proc_root)?;
    }
    for chat in &checkpoint.chats {
        let disposition = ChatRestore::of(chat);
        // A private holder authenticates the exact still-running server. Its
        // presence is the purpose of adoption, not permission to relaunch it.
        if disposition == ChatRestore::Retained {
            continue;
        }
        // A standalone owned Codex listener has no terminal lineage. Use the
        // confirmed checkpoint thread, pinned writers and account writer lock.
        // The actual launch rechecks them under its allocation reservation.
        #[cfg(target_os = "macos")]
        if disposition == ChatRestore::CodexListener
            && chat.source.terminal.is_none()
            && proc_root == std::path::Path::new("/proc")
        {
            let source = crate::upgrade::handoff::restored_chat(&chat.source, &chat.launch)?;
            let boot = host
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .proof()
                .boot_id
                .clone();
            super::chat::require_ended_codex_execution(host, &source, &boot)
                .map_err(|error| error.to_string())?;
            continue;
        }
        let terminal = TerminalSession {
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            id: chat.source.id,
            launch: chat
                .launch
                .terminal_recipe()
                .ok_or("Native exact recipe unavailable")?,
            transcript_path: None,
            resume_hint: None,
            continuity: TerminalContinuity::DetachedSameBoot {
                host_session_id: checkpoint.proof.host_session_id.clone(),
                boot_id: checkpoint.proof.boot_id.clone(),
                host_incarnation: checkpoint.proof.host_incarnation.clone(),
            },
        };
        ensure_no_surviving_process(&terminal, std::process::id(), proc_root)?;
    }
    if crate::daemon::termination_requested() {
        tracing::warn!(
            checkpoint = %store.path.display(),
            "skipped upgrade restore because the daemon was asked to stop; the checkpoint remains replayable"
        );
        return Ok(RestoredUpgrade::default());
    }
    // Restoration records its progress on disk, but retained-owner admission
    // must still use the exact Ready payload accepted at this boundary.
    let ready_checkpoint = (checkpoint.phase == Phase::Ready).then(|| checkpoint.clone());
    // Finishing a console intent must never admit unfinished recipe replay.
    let can_resume_console = checkpoint.phase != Phase::Prepared && checkpoint.terminals.is_empty();
    let restoring_digest = store.transition_restore_phase(&saved_digest, Phase::Restoring)?;
    checkpoint.phase = Phase::Restoring;
    host.lock()
        .unwrap_or_else(|p| p.into_inner())
        .retained_startup_checkpoint = Some(checkpoint.clone());
    let mut adopted = Vec::new();
    let mut unattached = Vec::new();
    let mut reattached = Vec::new();
    let mut interrupted_setups = false;
    // Restarts stay serial: a Codex TUI needs its exact listener first, and a
    // failed restart must be positively stopped before restore proceeds. Share
    // lock queue time so one external lock holder cannot delay every restart
    // by another minute while this daemon cannot yet accept clients.
    let queue_budget = crate::chat::runtime::UpgradeRestoreQueueBudget::default();
    // Verified updates need the existing successor roster. Ordinary startup
    // can defer an unopened chat once it knows no candidate needs its author.
    let candidate_authors = if allow_idle_deferral
        && checkpoint
            .chats
            .iter()
            .any(|chat| ChatRestore::of(chat) != ChatRestore::Retained)
    {
        super::candidates::Handle::open()
            .and_then(|handle| handle.author_lineages())
            .inspect_err(|error| tracing::warn!(%error, "cannot verify candidate authors before deferring provider restarts"))
            .ok()
    } else {
        None
    };
    let restored = (|| {
        // A managed CLI connects to its thread's server. Recreate that exact
        // actor first; starting the TUI first races a socket that does not exist.
        for chat in &checkpoint.chats {
            if ChatRestore::of(chat) == ChatRestore::CodexListener {
                restart_or_stop(
                    host,
                    chat,
                    &mut unattached,
                    &queue_budget,
                    candidate_authors.as_ref(),
                )?;
            }
        }
        // Carried terminals are adopted before anything is relaunched: their
        // processes have been waiting unattended since the previous daemon left.
        for terminal in &checkpoint.carried {
            if crate::daemon::termination_requested() {
                return Err(RESTORE_TERMINATED.to_owned());
            }
            let continued = adopt_carried_terminal(
                host,
                terminal,
                holders,
                proc_root,
                !checkpoint.preserve_carried,
            );
            let recovery = host
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .startup_recovery()
                .map(str::to_owned);
            if let Some(error) = recovery {
                return Err(error);
            }
            if continued {
                adopted.push(terminal.source.id);
            } else if crate::upgrade::is_worktree_setup_recipe(&terminal.source.launch) {
                interrupted_setups = true;
                setup_restore::retain_pane(host, &terminal.source, &terminal.source.launch);
            } else if checkpoint.preserve_carried {
                if can_resume_console
                    && restore_interrupted_console(
                        host,
                        ready_checkpoint.as_ref().unwrap_or(&checkpoint),
                        terminal,
                        holders,
                    )?
                {
                    adopted.push(terminal.source.id);
                    reattached.push(terminal.source.id);
                    continue;
                }
                return Err(format!(
                    "Terminal {} could not be authenticated for continued ownership; no recipe restart was authorized. Its checkpoint was retained for explicit recovery",
                    terminal.source.id
                ));
            }
        }
        // Completed paired views are deliberately absent from the execution
        // checkpoint, but their authenticated holders retain the final screen.
        // Restore those receipts before requiring a native pair to match.
        if checkpoint.chats.iter().any(|chat| {
            chat.source.terminal.is_some() && chat.source.native_continuity.retains_provider()
        }) {
            restore_orphaned_holders(host)?;
        }
        // Each retained conversation has its own provider holder, which a
        // refused reattachment leaves untouched: nothing was started, relaunched
        // or resent for it. So one refusal, such as Codex no longer finding the
        // thread's rollout, is that conversation's problem to report, not a
        // reason to keep every other session and the daemon itself down.
        for chat in &checkpoint.chats {
            if ChatRestore::of(chat) != ChatRestore::Retained
                || reattached.contains(&chat.source.id)
            {
                continue;
            }
            if crate::daemon::termination_requested() {
                return Err(RESTORE_TERMINATED.to_owned());
            }
            let restore = if let Some(ready) = &ready_checkpoint {
                super::chat::restore_ready_checkpoint(host, &chat.source, ready).map(|_| ())
            } else {
                super::chat::restore_upgrade(host, chat)
            };
            if let Err(reason) = restore {
                if crate::daemon::termination_requested() {
                    return Err(RESTORE_TERMINATED.to_owned());
                }
                tracing::warn!(session = %chat.source.id, %reason,
                    "retained native conversation could not be reattached after the upgrade; its holder and checkpoint evidence were kept and nothing was restarted or resent");
                host.lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .native_adoption_failures
                    .remember_upgrade(chat, &reason);
                unattached.push(UnattachedChat::new(chat.clone(), reason));
            } else {
                reattached.push(chat.source.id);
            }
        }
        for terminal in &checkpoint.terminals {
            if crate::daemon::termination_requested() {
                return Err(RESTORE_TERMINATED.to_owned());
            }
            if crate::upgrade::is_worktree_setup_recipe(&terminal.source.launch) {
                interrupted_setups = true;
                setup_restore::retain_pane(host, &terminal.source, &terminal.recipe);
                continue;
            }
            // An unattached conversation's paired view would reconnect to its
            // retained server as a new, unowned client. Keep it as evidence.
            if let Some(chat) = unattached
                .iter_mut()
                .find(|chat| chat.summary.id == terminal.source.id)
            {
                tracing::warn!(terminal = %terminal.source.id,
                    "not relaunching the paired view of an unattached native conversation; its checkpoint entry was kept as evidence");
                chat.terminal = Some(terminal.clone());
                continue;
            }
            let pair = checkpoint.chats.iter().find(|chat| {
                chat.launch.provider == crate::agent::Provider::Codex
                    && chat.source.id == terminal.source.id
                    && chat
                        .source
                        .terminal
                        .as_ref()
                        .is_some_and(|source| source.id == terminal.source.id)
            });
            let mut session = if let Some(chat) = pair {
                crate::upgrade::handoff::paired_terminal_source(chat, terminal)?
            } else {
                terminal.source.clone()
            };
            if pair.is_none() {
                session.launch = terminal.recipe.clone();
            }
            session.continuity = TerminalContinuity::RelaunchAvailable {
                recipe: session.launch.clone(),
                last_exit: None,
            };
            let paired = {
                let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
                state.chats.get_mut(&session.id).is_some_and(|record| {
                    if !super::chat::owns_codex_listener(&record.session) {
                        return false;
                    }
                    record.returning_terminal = true;
                    true
                })
            };
            let previous = checkpoint_relaunch_history(
                host,
                &terminal.source,
                &terminal.previous_sources,
                &terminal.relaunches,
                &terminal.options,
            );
            let (descriptor, _) = start_terminal_view_owned(
                host,
                0,
                session,
                terminal.options.clone(),
                None,
                paired,
                None,
                previous,
                None,
                pair.is_some().then(|| terminal.recipe.clone()),
            )
            .map_err(|error| error.message)?;
            let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
            if paired && let Some(chat) = state.chats.get_mut(&terminal.source.id) {
                chat.returning_terminal = false;
                chat.session.terminal = Some(Box::new(descriptor.session));
            }
            state
                .adopt_upgrade_lineage(
                    &terminal.source,
                    &terminal.previous_sources,
                    &terminal.relaunches,
                )
                .map_err(|error| error.message)?;
        }
        for chat in &checkpoint.chats {
            if ChatRestore::of(chat) != ChatRestore::Relaunch {
                continue;
            }
            if crate::daemon::termination_requested() {
                return Err(RESTORE_TERMINATED.to_owned());
            }
            restart_or_stop(
                host,
                chat,
                &mut unattached,
                &queue_budget,
                candidate_authors.as_ref(),
            )?;
        }
        let recovered = {
            let state = host.lock().unwrap_or_else(|p| p.into_inner());
            checkpoint
                .chats
                .iter()
                .filter_map(|chat| {
                    if unattached
                        .iter()
                        .any(|entry| entry.summary.id == chat.source.id)
                    {
                        return None;
                    }
                    let record = state.chats.get(&chat.source.id)?;
                    let mut replacement = record.session.clone();
                    replacement.launch.session_id = record.handle.session_id();
                    replacement.native_continuity = record.handle.native_continuity();
                    Some(crate::upgrade::handoff::RecoveredChat {
                        evidence: chat.clone(),
                        replacement,
                        aliases: Vec::new(),
                    })
                })
                .collect::<Vec<_>>()
        };
        store.record_recovered(&recovered)?;
        // Until this is durable, the checkpoint is the only record of what
        // was left unattached, so it must be written before that is consumed.
        store.record_unattached(&unattached, &reattached)?;
        Ok::<_, String>(())
    })();
    if let Err(mut error) = restored {
        let mut unproved_restart = false;
        // A retained helper started by this restore is provisional until the
        // checkpoint is accepted. On abort, release it without touching the
        // old agent binding or the original holders adopted above.
        for chat in &checkpoint.chats {
            if ChatRestore::of(chat) == ChatRestore::Retained {
                continue;
            }
            let id = chat.source.id;
            let provisional = {
                let state = host.lock().unwrap_or_else(|p| p.into_inner());
                state
                    .chats
                    .get(&id)
                    .is_some_and(|record| record.handle.actor_identity().is_some())
                    || state
                        .native_actor_startups
                        .get(&id)
                        .is_some_and(|startup| startup.local_source().is_none())
            };
            if provisional
                && let Err(stop) = super::chat::stop_failed_upgrade_restore(host, chat, true)
            {
                unproved_restart = true;
                error.push_str(&format!(
                    "; could not prove teardown of restarted chat {id}: {stop}"
                ));
            }
        }
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        if unproved_restart
            || state
                .terminals
                .values()
                .any(|record| !record.handle.is_completed())
            || state.chats.values().any(|record| record.handle.owns_work())
        {
            let message = format!(
                "Upgrade restore retained original ownership: {error}; checkpoint retained at {}",
                store.path.display()
            );
            state.upgrade_evidence = Some(store.clone());
            state.retain_startup_recovery(message.clone());
            return Err(message);
        }
        drop(state);
        // A synchronous failure can be retried only after positively closing
        // every newly started writer. A crash has no such proof and retains
        // Restoring, which is never automatically replayed for native sessions.
        let closed = close_failed_restore(host, &adopted, holders).is_ok();
        if closed {
            store.transition_restore_phase(&restoring_digest, Phase::Ready)?;
        }
        // Any failure observed while stopping is an abandoned replay, not a
        // broken one: report the stop and let the caller shut down promptly.
        if closed && crate::daemon::termination_requested() {
            tracing::warn!(
                checkpoint = %store.path.display(),
                %error,
                "abandoned upgrade restore because the daemon was asked to stop; the checkpoint remains replayable"
            );
            return Ok(RestoredUpgrade::default());
        }
        return Err(format!(
            "Upgrade restore failed: {error}; checkpoint retained at {}",
            store.path.display()
        ));
    }
    // Only now is every relaunched provider kept. Moving an agent earlier
    // would leave it on a descriptor that a failed restore then closes, which
    // a replay of this checkpoint could no longer recognize.
    let recovered = match store.recovered_chats() {
        Ok(recovered) => Some(recovered),
        Err(reason) => {
            tracing::warn!(%reason, "cannot read published lineage for agent adoption");
            None
        }
    };
    for chat in &checkpoint.chats {
        if ChatRestore::of(chat) != ChatRestore::Retained {
            restore_relaunched_execution_authority(host, recovered.as_ref(), chat.source.id);
        }
    }
    publish();
    if !unattached.is_empty() {
        tracing::warn!(
            conversations = unattached.len(),
            evidence = %store.unattached_path().display(),
            "the daemon upgrade finished, but native conversations it could not restore need attention"
        );
    }
    Ok(RestoredUpgrade {
        unattached: unattached.iter().map(|chat| chat.summary.id).collect(),
        finalization: Some(RestoreFinalization {
            store,
            interrupted_setups,
            #[cfg(target_os = "macos")]
            restoring_digest: Some(restoring_digest),
        }),
    })
}

/// Forgets unattached conversations whose native holder no longer exists,
/// as after a reboot or once the holder itself exited: nothing in cagents can
/// reattach or close them any more, so they would otherwise warn forever.
/// Their identity stays in the log for manual recovery from provider storage.
/// A conversation whose restart was stopped never has a holder, so its notice
/// lasts until the next daemon start; its pane can reopen it at any time.
fn forget_departed_unattached(store: &crate::upgrade::handoff::Store) {
    use crate::daemon::holder_registry::{self as registry, Kind};
    let conversations = match store.unattached() {
        Ok(conversations) if conversations.is_empty() => return,
        Ok(conversations) => conversations,
        Err(error) => {
            tracing::warn!(%error, "cannot read unattached-conversation evidence");
            return;
        }
    };
    let directory = match registry::directory(Kind::Native) {
        Ok(directory) => directory,
        Err(error) => {
            tracing::warn!(%error, "cannot inspect native holders for unattached conversations");
            return;
        }
    };
    let departed = conversations
        .iter()
        .filter(|conversation| {
            let gone = match registry::evidence(
                &registry::socket(&directory, conversation.id),
                Kind::Native,
            ) {
                Ok(None) => true,
                // A record outliving its holder process, as after that holder
                // was killed, leaves nothing to reattach or close either.
                Ok(Some(record)) => !record.holder.is_current(),
                Err(error) => {
                    tracing::warn!(session = %conversation.id, %error,
                        "kept unattached conversation whose holder evidence cannot be read");
                    false
                }
            };
            if gone {
                tracing::warn!(session = %conversation.id,
                    conversation = ?conversation.conversation,
                    working_directory = %conversation.working_directory.display(),
                    "the native holder of an unattached conversation is gone; reopen it from its provider's session storage if it is still wanted");
            }
            gone
        })
        .map(|conversation| conversation.id)
        .collect::<Vec<_>>();
    if let Err(error) = store.record_unattached(&[], &departed) {
        tracing::warn!(%error, "could not forget unattached conversations whose holders are gone");
    }
}

/// The update evidence this daemon restored from, or else whatever the
/// update that verifies it reads.
fn deliberate_close_evidence(
    host: &SharedHost,
) -> Result<Option<Arc<crate::upgrade::handoff::Store>>, String> {
    let store = host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .upgrade_evidence
        .clone();
    match store {
        Some(store) => Ok(Some(store)),
        None => Ok(crate::upgrade::handoff::Store::existing()?.map(Arc::new)),
    }
}

/// A record that this daemon is closing or stopping the conversation `id` on
/// purpose, without anyone asking, so the update that handed it over accounts
/// for it rather than reporting it lost. Its recovered lineage is kept with
/// the record, since closing forgets it.
///
/// Take one just before the close or stop, and end it once that returns,
/// without the host lock held. The record then stands only if the
/// conversation is no longer listed. One the attempt left running is
/// withdrawn, so anything that later loses it is a loss. So is one whose stop
/// was still unconfirmed when the attempt returned: should it stop after
/// all, the update reports it missing rather than risk hiding a loss.
pub(super) struct DeliberateClose<'a> {
    host: &'a SharedHost,
    id: TerminalId,
    recorded: bool,
}

impl<'a> DeliberateClose<'a> {
    /// Records the close, when an update handed this daemon the
    /// conversation. Failing to write that record, the caller leaves it
    /// running. Evidence that can't be read accounts for nothing either way,
    /// so it does not hold the close back.
    pub(super) fn record(
        host: &'a SharedHost,
        id: TerminalId,
        reason: crate::upgrade::handoff::CloseReason,
    ) -> Result<Self, String> {
        let store = match deliberate_close_evidence(host) {
            Ok(store) => store,
            Err(error) => {
                tracing::warn!(session = %id, %error, "update evidence is unreadable; closing without recording it");
                None
            }
        };
        let recorded = match store {
            Some(store) => {
                let serving = host
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .proof()
                    .clone();
                store.record_retired(id, &serving, reason)?
            }
            None => false,
        };
        Ok(Self { host, id, recorded })
    }
}

impl Drop for DeliberateClose<'_> {
    fn drop(&mut self) {
        if !self.recorded {
            return;
        }
        // Listed as inventory will list it once the stop releases the fence
        // that lists it meanwhile.
        let running = {
            let state = self.host.lock().unwrap_or_else(|p| p.into_inner());
            state
                .chats
                .get(&self.id)
                .is_some_and(|record| super::chat::lists_chat_record(&state, record))
        };
        if !running {
            return;
        }
        let withdrawn = deliberate_close_evidence(self.host)
            .and_then(|store| store.map_or(Ok(()), |store| store.forget_retired(self.id)));
        if let Err(error) = withdrawn {
            tracing::warn!(session = %self.id, %error, "could not withdraw the record of a conversation left open");
        }
    }
}

/// Explicit conversation closure ends the need to retain its issued pane aliases.
pub(super) fn retire_recovered_upgrade_chat(host: &SharedHost, id: TerminalId) {
    let store = host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .upgrade_evidence
        .clone();
    if let Some(store) = store
        && let Err(error) = store.retire_recovered(id)
    {
        tracing::warn!(session = %id, %error, "could not retire closed conversation recovery evidence");
    }
}

/// Retires the stopped-restart evidence of a conversation started again.
pub(super) fn retire_stopped_upgrade_chat(host: &SharedHost, id: TerminalId) {
    let Some(store) = host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .upgrade_evidence
        .clone()
    else {
        return;
    };
    if let Err(error) = store.retire_stopped_unattached(id) {
        tracing::warn!(session = %id, %error,
            "could not retire the evidence of a reopened conversation");
    }
}

/// Why the last update's restore stopped the conversation `source` names.
pub(super) fn stopped_upgrade_reason(
    host: &SharedHost,
    source: &crate::chat::Session,
) -> Option<String> {
    host.lock()
        .unwrap_or_else(|p| p.into_inner())
        .upgrade_evidence
        .clone()?
        .stopped_reason(source)
}

/// Forgets that a retained native conversation was left unattached by an
/// upgrade, once it has been reattached or explicitly closed.
pub(super) fn retire_unattached_upgrade_chat(host: &SharedHost, id: TerminalId) {
    let Some(store) = host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .upgrade_evidence
        .clone()
    else {
        return;
    };
    if let Err(error) = store.retire_unattached(id) {
        tracing::warn!(session = %id, %error,
            "could not retire resolved unattached-conversation evidence");
    }
}

/// How many times a carried terminal's holder is asked for it before the
/// terminal is given up, and how long apart: a holder busy with another
/// connection answers the next one.
const ADOPTION_ATTEMPTS: u32 = 3;
const ADOPTION_RETRY: Duration = Duration::from_millis(500);
/// How long the processes of a carried terminal that could not be adopted may
/// take to end, once their holder hangs them up, before a restart is refused.
const ABANDONED_EXIT_GRACE: Duration = Duration::from_secs(2);

fn restore_interrupted_console(
    host: &SharedHost,
    checkpoint: &crate::upgrade::handoff::Checkpoint,
    terminal: &crate::upgrade::handoff::Carried,
    holders: Option<&std::path::Path>,
) -> Result<bool, String> {
    use crate::daemon::holder_registry::{self as registry, Kind};

    let id = terminal.source.id;
    // The validated checkpoint has already matched this carried descriptor
    // to the chat's exact issued pair.
    let Some(chat) = checkpoint.chats.iter().find(|chat| {
        chat.source.id == id
            && matches!(
                chat.source.native_continuity,
                crate::chat::NativeContinuity::RetainedClaudeActor { protocol: 2 }
            )
    }) else {
        return Ok(false);
    };
    let Some(holders) = holders else {
        return Ok(false);
    };
    if crate::agent_execution::console_agent(&terminal.source.launch).is_none()
        || registry::recovery_candidate(&holder_socket(holders, id), Kind::Terminal)?.is_some()
        || !super::agent_execution::registry(host)?
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .has_console_relaunch(id)?
    {
        return Ok(false);
    }

    // A prior restore may have released the old view and journaled the
    // replacement before stopping. Let the retained actor authenticate that
    // intent and publish its new pair through the regular console path.
    if checkpoint.phase == crate::upgrade::handoff::Phase::Ready {
        super::chat::restore_ready_checkpoint(host, &chat.source, checkpoint)?;
    } else {
        super::chat::restore_upgrade(host, chat)?;
    }
    let state = host.lock().unwrap_or_else(|p| p.into_inner());
    let paired = state
        .chats
        .get(&id)
        .and_then(|chat| chat.paired_terminal.as_ref());
    if !state.terminals.get(&id).is_some_and(|terminal| {
        !terminal.handle.is_completed()
            && terminal.handle.holder_identity().is_some()
            && paired.is_some_and(|paired| paired.same_worker(&terminal.handle))
    }) {
        return Err(format!(
            "The retained console {id} did not restore its live pair"
        ));
    }
    Ok(true)
}

/// Adopts a carried terminal from the holder its predecessor left it with,
/// reporting whether it did.
///
/// Its process has already outlived one daemon, so no failure here aborts the
/// rest of the restore: a terminal whose holder is gone is restarted from its
/// safe recipe once nothing of it survives, and otherwise left for the user,
/// since starting a second copy beside a surviving one could corrupt its work.
fn adopt_carried_terminal(
    host: &SharedHost,
    terminal: &crate::upgrade::handoff::Carried,
    holders: Option<&std::path::Path>,
    proc_root: &std::path::Path,
    allow_restart: bool,
) -> bool {
    let id = terminal.source.id;
    #[cfg(target_os = "macos")]
    let parked = host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .parks_update_terminal(id);
    #[cfg(not(target_os = "macos"))]
    let parked = false;
    let mut error = "no directory for holders".to_owned();
    if let Some(holders) = holders {
        let socket = holder_socket(holders, id);
        for attempt in 1..=ADOPTION_ATTEMPTS {
            let previous = (|| {
                if let Some(record) = crate::daemon::holder_registry::recovery_candidate(
                    &socket,
                    crate::daemon::holder_registry::Kind::Terminal,
                )? {
                    let proof = host
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .proof()
                        .clone();
                    let (recovery, screen_lost) =
                        crate::terminal::inspect_holder(&socket, &record, &proof)?;
                    // A failed prior restore may already have rotated the
                    // holder's owner. Preserve that intermediate receipt too.
                    if !std::iter::once(&recovery.source)
                        .chain(&recovery.previous_sources)
                        .any(|source| {
                            source.id == terminal.source.id
                                && source.launch == terminal.source.launch
                                && source.continuity.live_proof()
                                    == terminal.source.continuity.live_proof()
                        })
                    {
                        return Err("holder does not retain the checkpoint's issued lineage".into());
                    }
                    return Ok((recovery, screen_lost));
                }
                Ok::<_, String>((
                    crate::terminal::holder::Recovery {
                        source: terminal.source.clone(),
                        previous_sources: terminal.previous_sources.clone(),
                        relaunches: terminal.relaunches.clone(),
                        options: terminal.options.clone(),
                        execution_environment: None,
                        execution_recipe: None,
                        archived_history: None,
                    },
                    false,
                ))
            })();
            let (previous, screen_lost) = match previous {
                Ok(previous) => previous,
                Err(failure) => {
                    error = failure;
                    break;
                }
            };
            let mut session = terminal.source.clone();
            session.continuity = TerminalContinuity::RelaunchAvailable {
                recipe: session.launch.clone(),
                last_exit: None,
            };
            let hosted_before = host
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .terminals
                .contains_key(&id);
            match start_terminal_view(
                host,
                0,
                session,
                previous.options.clone(),
                previous.execution_environment.clone(),
                false,
                Some(socket.clone()),
                Some(previous.clone()),
            ) {
                Ok(_) => {
                    let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
                    if let Err(error) = state.record_adopted_original(
                        &previous,
                        screen_lost,
                        terminal.source.resume_hint.as_deref(),
                    ) {
                        tracing::warn!(terminal = %id, error = %error.message,
                            "adopted a carried terminal but could not record its lineage");
                        state.retain_startup_recovery(format!("Terminal {id} adoption retained its original owner but lineage restoration failed: {}", error.message));
                    } else {
                        tracing::info!(terminal = %id, "adopted a terminal carried across the upgrade");
                    }
                    drop(state);
                    if parked {
                        // The selected daemon publishes execution authority
                        // after every parked worker confirms promotion.
                        return true;
                    }
                    if let Err(error) = restore_terminal_execution_authority(
                        host,
                        &previous.source,
                        &previous.previous_sources,
                    ) {
                        tracing::warn!(terminal = %id, %error, "terminal survived but execution authority could not be restored");
                        host.lock().unwrap_or_else(|p| p.into_inner()).retain_startup_recovery(format!("Terminal {id} adoption retained its original owner but execution authority restoration failed: {error}"));
                    }
                    return true;
                }
                Err(failure) => {
                    error = failure.message;
                    let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
                    if !hosted_before
                        && state
                            .terminals
                            .get(&id)
                            .is_some_and(|record| !record.handle.is_completed())
                    {
                        // This attempt installed a live worker before failing:
                        // the holder committed to it, or its commit is
                        // ambiguous. Either way, never adopt again or retry
                        // its source publication automatically. Keep this
                        // exact original for inspection and explicit Close,
                        // with everything a successful adoption records, and
                        // stop the restore without restoring its execution
                        // authority.
                        let mut message = format!(
                            "Terminal {id} adoption retained its original owner but its source publication failed: {error}"
                        );
                        if let Err(lineage) = state.record_adopted_original(
                            &previous,
                            screen_lost,
                            terminal.source.resume_hint.as_deref(),
                        ) {
                            message.push_str(&format!(
                                "; its lineage could not be recorded: {}",
                                lineage.message
                            ));
                        }
                        tracing::warn!(terminal = %id, %error,
                            "adopted a carried terminal whose source publication failed; recovery-only startup required");
                        state.retain_startup_recovery(message);
                        return true;
                    }
                    // A worker this attempt installed that already completed
                    // keeps its final screen; it still inherits the lineage.
                    if !hosted_before
                        && state.terminals.contains_key(&id)
                        && let Err(lineage) = state.record_adopted_original(
                            &previous,
                            screen_lost,
                            terminal.source.resume_hint.as_deref(),
                        )
                    {
                        tracing::warn!(terminal = %id, error = %lineage.message,
                            "completed carried terminal could not record its lineage");
                    }
                    if state.startup_recovery().is_some() {
                        return false; // never re-adopt an ACK-ambiguous original
                    }
                }
            }
            // A holder that stopped listening does not start again.
            if attempt == ADOPTION_ATTEMPTS || !socket.exists() {
                break;
            }
            thread::sleep(ADOPTION_RETRY);
        }
        // A completed root is absent from the process scan, but its live
        // registered holder still owns the result. Adoption failure must not
        // reinterpret that result as permission to execute its recipe again.
        match crate::terminal::holder::evidence(&socket) {
            Ok(Some(record)) if record.holder.is_current() => {
                tracing::warn!(terminal = %id, %error,
                    "registered holder still owns this terminal; recipe fallback is refused");
                return false;
            }
            Err(evidence_error) => {
                tracing::warn!(terminal = %id, %error, %evidence_error,
                    "holder ownership could not be validated; recipe fallback is refused");
                return false;
            }
            _ => {}
        }
    }
    if !allow_restart {
        tracing::warn!(terminal = %id, %error, "confirmed continuation requires its original holder; recipe restart is refused");
        return false;
    }
    if crate::upgrade::is_worktree_setup_recipe(&terminal.source.launch) {
        tracing::warn!(terminal = %id, %error,
            "worktree setup lost its authenticated holder; its command was not replayed");
        return false;
    }
    let recipe = match crate::upgrade::checkpoint_recipe(&terminal.source, &terminal.relaunches) {
        Ok(recipe) => recipe,
        Err(unsafe_recipe) => {
            tracing::warn!(terminal = %id, %error, %unsafe_recipe,
                "could not adopt a carried terminal, which cannot safely be restarted");
            return false;
        }
    };
    let deadline = Instant::now() + ABANDONED_EXIT_GRACE;
    while let Err(survivor) =
        crate::upgrade::ensure_no_surviving_process(&terminal.source, std::process::id(), proc_root)
    {
        if Instant::now() >= deadline {
            tracing::warn!(terminal = %id, %error, %survivor,
                "could not adopt a carried terminal whose processes survive; it is not restarted beside them");
            return false;
        }
        thread::sleep(Duration::from_millis(50));
    }
    tracing::warn!(terminal = %id, %error, program = %recipe.program,
        "could not adopt a carried terminal; restarting it");
    let mut session = terminal.source.clone();
    session.launch = recipe;
    session.continuity = TerminalContinuity::RelaunchAvailable {
        recipe: session.launch.clone(),
        last_exit: None,
    };
    let previous = checkpoint_relaunch_history(
        host,
        &terminal.source,
        &terminal.previous_sources,
        &terminal.relaunches,
        &terminal.options,
    );
    let restarted = start_terminal_view(
        host,
        0,
        session,
        terminal.options.clone(),
        None,
        false,
        None,
        previous,
    )
    .and_then(|_| {
        host.lock()
            .unwrap_or_else(|p| p.into_inner())
            .adopt_upgrade_lineage(
                &terminal.source,
                &terminal.previous_sources,
                &terminal.relaunches,
            )
    });
    if let Err(error) = restarted {
        tracing::warn!(terminal = %id, error = %error.message,
            "could not restart a carried terminal");
    }
    false
}

/// Preserve the verified launch history in the new holder before a reissued
/// terminal becomes visible. A same-boot holder can keep the exact old
/// descriptors through an ordinary successor crash.
fn checkpoint_relaunch_history(
    host: &SharedHost,
    source: &TerminalSession,
    previous_sources: &[TerminalSession],
    relaunches: &[crate::terminal_ipc::UpgradeRelaunch],
    options: &TerminalSpawnOptions,
) -> Option<crate::terminal::holder::Recovery> {
    let boot = host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .proof()
        .boot_id
        .clone();
    std::iter::once(source)
        .chain(previous_sources)
        .all(|issued| {
            issued
                .continuity
                .live_proof()
                .is_some_and(|owner| owner.boot_id == boot)
        })
        .then(|| crate::terminal::holder::Recovery {
            source: source.clone(),
            previous_sources: previous_sources.to_vec(),
            relaunches: relaunches.to_vec(),
            options: options.clone(),
            execution_environment: None,
            execution_recipe: None,
            archived_history: None,
        })
}

/// Positively ends everything a failed restore started, so the checkpoint
/// can be replayed. Terminals it adopted are carried back to their holders
/// instead, to be adopted again by that replay.
fn close_failed_restore(
    host: &SharedHost,
    adopted: &[TerminalId],
    holders: Option<&std::path::Path>,
) -> Result<(), String> {
    if let Some(holders) = holders {
        for &id in adopted {
            let handle = host
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .terminals
                .get(&id)
                .map(|record| record.handle.clone());
            if let Some(handle) = handle {
                if handle.is_completed() {
                    handle.preserve_completed_for_restart();
                } else if let Err(error) = handle.carry(holder_socket(holders, id)) {
                    tracing::warn!(terminal = %id, %error,
                        "could not return an adopted terminal to its holder after a failed restore");
                    // Completion can race the carry request. Synchronize with
                    // teardown before taking its final holder, or deliberately
                    // orphan the still-live registered PTY without a screen.
                    handle.preserve_for_restart()?;
                }
            }
        }
    }
    let (chats, terminals) = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        (
            state
                .chats
                .values()
                .map(|record| record.handle.clone())
                .collect::<Vec<_>>(),
            state
                .terminals
                .values()
                .map(|record| record.handle.clone())
                .collect::<Vec<_>>(),
        )
    };
    for chat in chats {
        if chat.native_continuity().retains_provider() {
            chat.preserve_for_restart()?;
        } else {
            chat.close()?;
        }
        if chat.owns_work() {
            return Err("Failed restore still has unconfirmed native work".into());
        }
    }
    for terminal in terminals {
        if !terminal.is_completed()
            && terminal.close_checked(true) != crate::terminal_ipc::TerminalCloseResult::Closed
        {
            return Err("Failed restore still has unconfirmed terminal processes".into());
        }
    }
    Ok(())
}

enum TerminalPaneStart<'a> {
    Unbound,
    Pending(CardId, Option<&'a std::path::Path>),
    Retry(&'a CapturedTerminalSource),
}

pub(crate) fn spawn_terminal(
    shared: &SharedHost,
    client_id: ClientId,
    session: TerminalSession,
    options: TerminalSpawnOptions,
) -> Result<TerminalDescriptor, ProtocolError> {
    spawn_client_terminal(
        shared,
        client_id,
        session,
        options,
        TerminalPaneStart::Unbound,
        true,
    )
    .map(|(terminal, _)| terminal)
}

pub(super) fn spawn_terminal_retry(
    shared: &SharedHost,
    client_id: ClientId,
    session: TerminalSession,
    options: TerminalSpawnOptions,
    capture: &CapturedTerminalSource,
) -> Result<TerminalDescriptor, ProtocolError> {
    spawn_client_terminal(
        shared,
        client_id,
        session,
        options,
        TerminalPaneStart::Retry(capture),
        true,
    )
    .map(|(terminal, _)| terminal)
}

/// Reuse ordinary spawn admission and return the worker paired with the
/// descriptor during publication, even if the slot is reused afterwards.
pub(super) fn spawn_recovered_terminal(
    shared: &SharedHost,
    client: ClientId,
    request: crate::terminal_ipc::ClientRequest,
) -> Result<(TerminalDescriptor, uuid::Uuid), ProtocolError> {
    use crate::terminal_ipc::ClientRequest;
    let (terminal, handle) = match request {
        ClientRequest::Spawn { session, options } => spawn_client_terminal(
            shared,
            client,
            session,
            options,
            TerminalPaneStart::Unbound,
            false,
        )?,
        ClientRequest::SpawnTerminalRetry {
            capture,
            session,
            options,
        } => spawn_client_terminal(
            shared,
            client,
            session,
            options,
            TerminalPaneStart::Retry(&capture),
            false,
        )?,
        _ => unreachable!("recovery prepares an ordinary or shared terminal Spawn"),
    };
    Ok((terminal, handle.execution_instance()))
}

fn spawn_client_terminal(
    shared: &SharedHost,
    client_id: ClientId,
    mut session: TerminalSession,
    options: TerminalSpawnOptions,
    pane: TerminalPaneStart<'_>,
    subscribe: bool,
) -> Result<(TerminalDescriptor, TerminalHandle), ProtocolError> {
    // Only a native actor's paired view or a trusted checkpoint can issue
    // allocation evidence. A generic client spawn is an ordinary terminal.
    session.owned_codex_listener = None;
    start_terminal_view_owned_reserved(
        shared,
        client_id,
        session,
        options,
        None,
        false,
        None,
        None,
        pane,
        None,
        None,
        None,
        super::agent_execution::terminals::acting_for(shared, client_id),
        subscribe,
    )
}

fn pending_save_conflict() -> ProtocolError {
    ProtocolError::new(
        ProtocolErrorCode::ViewConflict,
        super::model::Registry::VIEW_SOURCE_CONFLICT,
        true,
    )
}

fn read_pending_terminal(
    shared: &SharedHost,
    registry: &super::model::Registry,
    pane: crate::model::CardId,
    terminal_id: TerminalId,
) -> Result<super::workspace::PendingTerminal, ProtocolError> {
    super::workspace::pending_terminal(registry, pane, terminal_id).map_err(|error| {
        // An existing worker cannot borrow another pane's withdrawn intent.
        if error.code == ProtocolErrorCode::TerminalNotFound
            && shared
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .publication_pending
                .contains_key(&terminal_id)
        {
            pending_save_conflict()
        } else {
            error
        }
    })
}

/// Persist the exact resident publication intent; this never enters spawn
/// admission, even when retirement overtakes an earlier inventory read.
pub(super) fn retry_pending_terminal_save(
    shared: &SharedHost,
    pane: crate::model::CardId,
    terminal_id: TerminalId,
) -> Result<(), ProtocolError> {
    let writer = super::workspace::writer(shared)?;
    let registry = writer.lock().unwrap_or_else(|p| p.into_inner());
    let reservation = read_pending_terminal(shared, &registry, pane, terminal_id)?;
    let (handle, options) = {
        let state = shared.lock().unwrap_or_else(|p| p.into_inner());
        state.ensure_retention_available(&[terminal_id])?;
        let record = state.terminals.get(&terminal_id).ok_or_else(|| {
            ProtocolError::new(
                ProtocolErrorCode::TerminalNotFound,
                "This terminal is no longer hosted. Its pending save was kept.",
                false,
            )
        })?;
        match state.publication_pending.get(&terminal_id) {
            Some(pending)
                if pending.pane == Some(pane) && pending.handle.same_worker(&record.handle) => {}
            Some(_) => return Err(pending_save_conflict()),
            None if reservation.pane_is_pending() => return Err(pending_save_conflict()),
            None => return Ok(()),
        }
        (record.handle.clone(), record.options.clone())
    };
    // The publisher reacquires SQL before State and revalidates the original
    // pane under that transaction. A retry adds no subscriber or new worker.
    drop(registry);
    publish_installed_terminal(shared, None, terminal_id, &handle, &options).map(drop)
}

pub(super) fn spawn_pending_terminal(
    shared: &SharedHost,
    client_id: ClientId,
    pane: crate::model::CardId,
    terminal_id: TerminalId,
    options: TerminalSpawnOptions,
    transcript: Option<&std::path::Path>,
) -> Result<TerminalDescriptor, ProtocolError> {
    let session = {
        let writer = super::workspace::writer(shared)?;
        let registry = writer.lock().unwrap_or_else(|p| p.into_inner());
        read_pending_terminal(shared, &registry, pane, terminal_id)?.session
    };
    #[cfg(test)]
    super::workspace::pending_start_test_hook();
    start_terminal_view_owned(
        shared,
        client_id,
        session,
        options,
        None,
        false,
        None,
        None,
        Some((pane, transcript)),
        None,
    )
    .map(|(descriptor, _)| descriptor)
}

/// Returns the exact worker published with the descriptor. A subsequent lookup
/// by ID cannot establish ownership: another caller may already have replaced it.
pub(super) fn spawn_terminal_view_owned(
    shared: &SharedHost,
    client_id: ClientId,
    session: TerminalSession,
    options: TerminalSpawnOptions,
    execution_environment: Option<crate::terminal_ipc::ChatExecutionEnvironment>,
    paired: bool,
) -> Result<(TerminalDescriptor, TerminalHandle), ProtocolError> {
    start_terminal_view_owned(
        shared,
        client_id,
        session,
        options,
        execution_environment,
        paired,
        None,
        None,
        None,
        None,
    )
}

type ManagedTerminalDirectory = (
    super::agent_execution::SharedRegistry,
    super::agent_execution::working_directory::Opened,
);

pub(super) fn spawn_handoff_terminal(
    shared: &SharedHost,
    client_id: ClientId,
    session: TerminalSession,
    options: TerminalSpawnOptions,
    mut environment: crate::terminal_ipc::ChatExecutionEnvironment,
    directory: Option<ManagedTerminalDirectory>,
) -> Result<(TerminalDescriptor, TerminalHandle), ProtocolError> {
    // Keep the old provider's execution settings. The new terminal gets
    // its own capability when the daemon registers its process.
    environment.0.remove(crate::agent_execution::AUTHORITY_ENV);
    start_terminal_view_owned_reserved(
        shared,
        client_id,
        session,
        options,
        Some(environment),
        false,
        None,
        None,
        TerminalPaneStart::Unbound,
        None,
        None,
        directory,
        None,
        true,
    )
}

/// Starts a terminal's worker, spawning its process or, given `adoption`,
/// adopting the one a predecessor daemon's holder waits with there.
fn start_terminal_view(
    shared: &SharedHost,
    client_id: ClientId,
    session: TerminalSession,
    options: TerminalSpawnOptions,
    execution_environment: Option<crate::terminal_ipc::ChatExecutionEnvironment>,
    paired: bool,
    adoption: Option<std::path::PathBuf>,
    previous: Option<crate::terminal::holder::Recovery>,
) -> Result<TerminalDescriptor, ProtocolError> {
    let execution_recipe = previous
        .as_ref()
        .and_then(|previous| previous.execution_recipe.clone());
    start_terminal_view_owned(
        shared,
        client_id,
        session,
        options,
        execution_environment,
        paired,
        adoption,
        previous,
        None,
        execution_recipe,
    )
    .map(|(descriptor, _)| descriptor)
}

/// Starts a terminal's worker, spawning its process or, given `adoption`,
/// adopting the one a predecessor daemon's holder waits with there.
fn start_terminal_view_owned(
    shared: &SharedHost,
    client_id: ClientId,
    session: TerminalSession,
    options: TerminalSpawnOptions,
    execution_environment: Option<crate::terminal_ipc::ChatExecutionEnvironment>,
    paired: bool,
    adoption: Option<std::path::PathBuf>,
    previous: Option<crate::terminal::holder::Recovery>,
    pending_pane: Option<(crate::model::CardId, Option<&std::path::Path>)>,
    execution_recipe: Option<crate::model::LaunchRecipe>,
) -> Result<(TerminalDescriptor, TerminalHandle), ProtocolError> {
    start_terminal_view_owned_reserved(
        shared,
        client_id,
        session,
        options,
        execution_environment,
        paired,
        adoption,
        previous,
        pending_pane.map_or(TerminalPaneStart::Unbound, |(pane, transcript)| {
            TerminalPaneStart::Pending(pane, transcript)
        }),
        execution_recipe,
        None,
        None,
        None,
        true,
    )
}

pub(super) fn spawn_codex_view_reserved(
    shared: &SharedHost,
    client_id: ClientId,
    session: TerminalSession,
    options: TerminalSpawnOptions,
    execution_environment: Option<crate::terminal_ipc::ChatExecutionEnvironment>,
    transition: &super::chat::TerminalViewReservation<'_>,
) -> Result<(TerminalDescriptor, TerminalHandle), ProtocolError> {
    start_terminal_view_owned_reserved(
        shared,
        client_id,
        session,
        options,
        execution_environment,
        true,
        None,
        None,
        TerminalPaneStart::Unbound,
        None,
        Some(transition),
        None,
        None,
        true,
    )
}

/// Restart only a thin console whose previous exact holder has proved closed.
/// Keep the issued aliases and accepted launch in the new holder, so a crash
/// before native re-pairing or a window save remains recoverable.
pub(super) fn spawn_console_replacement(
    shared: &SharedHost,
    session: TerminalSession,
    options: TerminalSpawnOptions,
    aliases: &[TerminalSession],
    requested: &crate::chat::Session,
) -> Result<(TerminalDescriptor, TerminalHandle), ProtocolError> {
    let (source, previous_sources) = aliases.split_last().ok_or_else(|| {
        ProtocolError::new(
            ProtocolErrorCode::InvalidRequest,
            "Console replacement has no authenticated previous view",
            false,
        )
    })?;
    let relaunches: Vec<_> = aliases
        .iter()
        .cloned()
        .map(|source| crate::terminal_ipc::UpgradeRelaunch {
            source,
            recipe: session.launch.clone(),
        })
        .collect();
    let previous = crate::terminal::holder::Recovery {
        source: source.clone(),
        previous_sources: previous_sources.to_vec(),
        relaunches: relaunches.clone(),
        options: options.clone(),
        execution_environment: None,
        execution_recipe: None,
        archived_history: None,
    };
    let (_, handle) = start_terminal_view_owned_reserved(
        shared,
        0,
        session,
        options,
        None,
        true,
        None,
        Some(previous),
        TerminalPaneStart::Unbound,
        None,
        Some(&super::chat::TerminalViewReservation::retained_console(
            requested,
        )),
        None,
        None,
        true,
    )?;
    let mut state = shared.lock().unwrap_or_else(|p| p.into_inner());
    state.adopt_upgrade_lineage(source, previous_sources, &relaunches)?;
    Ok((state.descriptor(0, source.id)?, handle))
}

fn start_terminal_view_owned_reserved(
    shared: &SharedHost,
    client_id: ClientId,
    mut session: TerminalSession,
    options: TerminalSpawnOptions,
    mut execution_environment: Option<crate::terminal_ipc::ChatExecutionEnvironment>,
    paired: bool,
    adoption: Option<std::path::PathBuf>,
    previous: Option<crate::terminal::holder::Recovery>,
    pane: TerminalPaneStart<'_>,
    execution_recipe: Option<crate::model::LaunchRecipe>,
    transition: Option<&super::chat::TerminalViewReservation<'_>>,
    mut directory: Option<ManagedTerminalDirectory>,
    owner: Option<crate::agent_execution::Lineage>,
    subscribe: bool,
) -> Result<(TerminalDescriptor, TerminalHandle), ProtocolError> {
    let (pending_pane, transcript, retry) = match pane {
        TerminalPaneStart::Unbound => (None, None, None),
        TerminalPaneStart::Pending(pane, transcript) => (Some(pane), transcript, None),
        TerminalPaneStart::Retry(capture) => {
            let crate::model::CardKind::Terminal(source) = &capture.before.kind else {
                return Err(pending_save_conflict());
            };
            if session.id == source.id
                || session.predecessor != Some(source.id)
                || session.recovery_origin != Some(source.recovery_origin.unwrap_or(source.id))
            {
                return Err(pending_save_conflict());
            }
            (None, None, Some((capture, source)))
        }
    };
    if shared
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .paused_update_terminals
        .contains(&session.id)
    {
        return Err(ProtocolError::new(
            ProtocolErrorCode::TerminalUnavailable,
            "This terminal is paused after an incomplete update; its original process could not be authenticated. Open a new terminal to continue without replaying its saved command.",
            false,
        ));
    }
    validate_launch(&session)?;
    validate_spawn_options(&options)?;
    // Chat and recovery control connections only carry acknowledgement of
    // ownership. Their windows attach separately to get presentation.
    let subscriber = (subscribe && execution_environment.is_none()).then_some(client_id);
    if owner.is_none() && retry.is_none() {
        let repair = {
            let state = shared.lock().unwrap_or_else(|p| p.into_inner());
            state
                .publication_pending
                .get(&session.id)
                .filter(|p| p.source == session && p.pane == pending_pane)
                .map(|p| p.handle.clone())
        };
        if let Some(handle) = repair {
            let descriptor =
                publish_installed_terminal(shared, subscriber, session.id, &handle, &options)?
                    .resolve_transcript();
            return Ok((descriptor, handle));
        }
    }
    let recovery = {
        let state = shared.lock().unwrap_or_else(|p| p.into_inner());
        // A terminal admitted as independent of recovery's originals starts
        // beside them, as a fresh conversation does.
        state
            .startup_recovery()
            .filter(|_| !state.recovery_independence.contains(session.id))
            .map(str::to_owned)
    };
    if let Some(message) = recovery {
        return Err(ProtocolError::new(
            ProtocolErrorCode::TerminalUnavailable,
            format!(
                "Startup recovery owns original terminals; no new starts are admitted: {message}"
            ),
            false,
        ));
    }

    if let Some(recipe) = &execution_recipe {
        if crate::upgrade::exact_conversation(recipe).is_none()
            || (adoption.is_some()
                && previous
                    .as_ref()
                    .and_then(|previous| previous.execution_recipe.as_ref())
                    != Some(recipe))
        {
            return Err(ProtocolError::new(
                ProtocolErrorCode::InvalidRequest,
                "Terminal restart execution does not match its authenticated source",
                false,
            ));
        }
        let mut effective = session.clone();
        effective.launch = recipe.clone();
        validate_launch(&effective)?;
    }
    if let Some(environment) = &mut execution_environment {
        execution_recipe
            .as_ref()
            .unwrap_or(&session.launch)
            .withhold_environment(&mut environment.0);
    }
    if adoption.is_some() {
        super::account_lifecycle::ensure_terminal_adoption(
            shared,
            execution_environment.as_ref().map(|value| &value.0),
            &crate::account::launch_credential_overrides(&session.launch),
        )?;
    }
    super::account_lifecycle::ensure_antigravity_launch(shared, &session.launch)?;
    super::account_lifecycle::ensure_launch(
        shared,
        &session.launch.working_directory,
        execution_environment
            .as_ref()
            .map(|value| &value.0)
            .unwrap_or(&session.launch.environment),
        &crate::account::launch_credential_overrides(&session.launch),
        execution_environment.is_none(),
    )?;
    if let Some(recipe) = &execution_recipe {
        // The pane retains its issued recipe, while the validated restart can
        // use another credential directory. Admit the command actually passed
        // to Worker as well as the immutable source retained above.
        let removals = crate::account::launch_credential_overrides(recipe);
        if adoption.is_some() {
            super::account_lifecycle::ensure_terminal_adoption(
                shared,
                execution_environment.as_ref().map(|value| &value.0),
                &removals,
            )?;
        }
        super::account_lifecycle::ensure_antigravity_launch(shared, recipe)?;
        super::account_lifecycle::ensure_launch(
            shared,
            &recipe.working_directory,
            execution_environment
                .as_ref()
                .map(|value| &value.0)
                .unwrap_or(&recipe.environment),
            &removals,
            execution_environment.is_none(),
        )?;
    }
    let terminal_id = session.id;
    #[cfg(target_os = "macos")]
    let parked = adoption.is_some()
        && shared
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .parks_update_terminal(terminal_id);
    #[cfg(not(target_os = "macos"))]
    let parked = false;
    let retained_environment = execution_environment.clone();
    // Adoption already inspected this holder's issued source. Keep that exact
    // receipt alias in the independently installed owner, including when the
    // startup commit fails; the relaunch projection has no ownership proof.
    let install_session = previous
        .as_ref()
        .map_or_else(|| session.clone(), |previous| previous.source.clone());
    #[cfg(target_os = "linux")]
    let may_defer_publication = client_id == 0
        && adoption.is_some()
        && previous.is_some()
        && pending_pane.is_none()
        && retry.is_none()
        && owner.is_none()
        && shared
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .workspace_reopening;
    // Pane reservations are read on the workspace writer, which is always
    // locked before HostState and never while holding it.
    let pending_writer = if parked {
        assert!(
            pending_pane.is_none(),
            "a carried holder has no fresh pane reservation"
        );
        None
    } else {
        match super::workspace::writer(shared) {
            Ok(writer) => Some(writer),
            #[cfg(target_os = "linux")]
            Err(_) if may_defer_publication => None,
            #[cfg(test)]
            Err(_) if pending_pane.is_none() && retry.is_none() => None,
            Err(error) => return Err(error),
        }
    };
    #[cfg(target_os = "linux")]
    let deferred_workspace = may_defer_publication && pending_writer.is_none();
    #[cfg(target_os = "linux")]
    let deferred_source = if deferred_workspace {
        // Take the same publication basis from the last committed model. If
        // even that read is unavailable, publication must compare the exact
        // saved descriptor before it can change an existing binding.
        super::model::Registry::read_reopening_workspace(|registry| {
            registry.terminal_publication_source(terminal_id)
        })
        .unwrap_or_else(|error| {
            tracing::debug!(%terminal_id, %error, "cannot read the carried terminal's workspace binding");
            None
        })
    } else {
        None
    };
    let mut original_reservation = None;
    let (holder_recovery, publication_source, pending_reservation) = {
        let mut registry = pending_writer
            .as_ref()
            .map(|writer| writer.lock().unwrap_or_else(|p| p.into_inner()));
        let reservation = registry
            .as_deref()
            .zip(pending_pane)
            .map(|(registry, pane)| read_pending_terminal(shared, registry, pane, terminal_id))
            .transpose()?;
        let publication_source = registry
            .as_deref()
            .map(|r| r.terminal_publication_source(terminal_id))
            .transpose()
            .map_err(model_unavailable)?
            .flatten();
        #[cfg(target_os = "linux")]
        let publication_source = publication_source.or(deferred_source);
        // Close and Retry serialize on this pane's canonical source. Keep
        // SQL admission until HostState exposes the replacement reservation:
        // a Close that commits first removes the source, and a Close that
        // follows this reservation has to keep the pane.
        let retry_admission = if let Some((capture, _)) = retry {
            let admission = registry
                .as_deref_mut()
                .ok_or_else(missing_registry)?
                .source_admission()
                .map_err(model_unavailable)?;
            admission
                .validate(capture)
                .map_err(|_| pending_save_conflict())?;
            Some(admission)
        } else {
            None
        };
        let mut state = shared.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(pending) = state.publication_pending.get(&terminal_id) {
            if owner.is_some() {
                return Err(super::agent_execution::terminals::used_terminal_id(
                    terminal_id,
                ));
            }
            if pending.source != session || pending.pane != pending_pane {
                return Err(pending_save_conflict());
            }
            let handle = pending.handle.clone();
            drop(state);
            drop(retry_admission);
            drop(registry);
            let descriptor =
                publish_installed_terminal(shared, subscriber, terminal_id, &handle, &options)?
                    .resolve_transcript();
            return Ok((descriptor, handle));
        }
        if let Some(reservation) = &reservation {
            // Completion is idempotent across clients, but an actor alone is
            // insufficient: its authoritative pane must still name it.
            if state.terminals.contains_key(&terminal_id) {
                if reservation.pane_is_pending() {
                    return Err(ProtocolError::new(
                        ProtocolErrorCode::ViewConflict,
                        super::model::Registry::VIEW_SOURCE_CONFLICT,
                        true,
                    ));
                }
                let descriptor = state.attach(client_id, terminal_id)?;
                let handle = state.terminals[&terminal_id].handle.clone();
                let descriptor = DescriptorProjection::new(descriptor, &handle);
                drop(state);
                drop(retry_admission);
                drop(registry);
                return Ok((descriptor.resolve_transcript(), handle));
            }
            if !reservation.accepts(&session) {
                return Err(ProtocolError::new(
                    ProtocolErrorCode::ViewConflict,
                    super::model::Registry::VIEW_SOURCE_CONFLICT,
                    true,
                ));
            }
        }
        // A saved setup recipe is evidence, never automatic replay permission.
        // Existing actor attachment above and authenticated holder adoption
        // below keep their original ownership paths; neither spawns a recipe.
        if crate::upgrade::is_worktree_setup_recipe(&session.launch) && adoption.is_none() {
            return Err(ProtocolError::new(
                ProtocolErrorCode::InvalidRequest,
                "Worktree setup was interrupted; review and explicitly resume it instead of replaying its saved recipe",
                false,
            ));
        }
        if let Some((_, predecessor)) = retry
            && (state.is_live(&predecessor.id)
                || state.removal_in_transition(predecessor.id)
                || state.removal_has_terminal_successor(predecessor))
        {
            return Err(pending_save_conflict());
        }
        if let Some(transcript) = transcript
            && session.transcript_path.is_none()
            && !crate::account::login::is_sign_in(&session.launch)
        {
            // Publication and repair still compare the original reservation.
            original_reservation = Some(session.clone());
            session.transcript_path = Some(transcript.to_path_buf());
        }
        let executed = execution_recipe.as_ref().map_or_else(
            || session.clone(),
            |recipe| TerminalSession {
                launch: recipe.clone(),
                ..session.clone()
            },
        );
        state.reserve_spawn_for_view_reserved(
            terminal_id,
            paired.then_some(&session),
            transition,
            session.transcript_path.as_deref(),
            // What it runs, which an upgrade's relaunch may set apart from
            // its descriptor.
            Some(&executed),
            adoption.is_some(),
        )?;
        if crate::account::login::is_codex_browser(&session.launch) {
            let reserved = state.reserve_browser_login(terminal_id).and_then(|()| {
                // An adopted process already owns its callback listener.
                if adoption.is_some() {
                    return Ok(());
                }
                crate::account::login::check_callback_port().map_err(|message| {
                    ProtocolError::new(ProtocolErrorCode::TerminalUnavailable, message, false)
                })
            });
            if let Err(error) = reserved {
                state.cancel_spawn(terminal_id);
                return Err(error);
            }
        }
        let holder = state.recover_holders.then(|| {
            let mut source = session.clone();
            source.continuity = TerminalContinuity::DetachedSameBoot {
                host_session_id: state.proof.host_session_id.clone(),
                boot_id: state.proof.boot_id.clone(),
                host_incarnation: state.proof.host_incarnation.clone(),
            };
            let (previous_sources, relaunches) = previous
                .map(|previous| {
                    let mut sources = previous.previous_sources;
                    sources.push(previous.source);
                    (sources, previous.relaunches)
                })
                .unwrap_or_default();
            crate::terminal::holder::Recovery {
                source,
                previous_sources,
                relaunches,
                options: options.clone(),
                execution_environment: retained_environment.clone(),
                execution_recipe: execution_recipe.clone(),
                archived_history: None,
            }
        });
        (holder, publication_source, reservation)
    };
    // The reservation is visible to a census on another connection before
    // the worker starts. Neither the registry nor HostState is locked here.
    #[cfg(test)]
    if let Some(hook) = AFTER_SPAWN_RESERVATION.with(|slot| slot.borrow_mut().take()) {
        hook();
    }

    // Fresh holders receive this exact daemon-issued source. Retain it after
    // successful startup instead of the caller's proofless relaunch projection.
    // Adoption keeps its independently installed previous source above.
    let registered_session = holder_recovery
        .as_ref()
        .map_or_else(|| session.clone(), |recovery| recovery.source.clone());

    let agent_authority = if paired {
        match super::agent_execution::registry(shared) {
            Ok(registry) => registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .retained_agent_authority(terminal_id)
                .unwrap_or_default(),
            Err(_) => Default::default(),
        }
    } else if adoption.is_none() {
        match super::agent_execution::registry(shared) {
            Ok(registry) => {
                let mut source = session.clone();
                let proof = shared
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .proof()
                    .clone();
                source.continuity = TerminalContinuity::Live {
                    host_session_id: proof.host_session_id,
                    boot_id: proof.boot_id,
                    host_incarnation: proof.host_incarnation,
                };
                source.resume_hint =
                    crate::model::agent_recovery::observed_hint_from_launch(&source.launch);
                let mut store = registry.lock().unwrap_or_else(|p| p.into_inner());
                // A relaunch or recovery names the session it replaces; it
                // inherits what that lineage owns once nothing else of it runs.
                // A session saved before predecessors were recorded names only
                // its root. Its spawn reservation above already shows it
                // starting, so its succession need not.
                let succeeded = session
                    .predecessor
                    .or(session.recovery_origin)
                    .filter(|predecessor| *predecessor != terminal_id)
                    .map_or(Ok(()), |predecessor| {
                        store
                            .succeed(
                                terminal_id,
                                predecessor,
                                session.recovery_origin,
                                |members| {
                                    shared
                                        .lock()
                                        .unwrap_or_else(|p| p.into_inner())
                                        .any_live(members)
                                },
                            )
                            .map(drop)
                    });
                drop(store);
                let reservation_eligible = session.predecessor.is_none()
                    && session.recovery_origin.is_none()
                    && session.continuity.live_proof().is_none()
                    && session.launch.arguments.is_empty()
                    && execution_environment.is_none()
                    && execution_recipe.is_none()
                    && directory.is_none()
                    && crate::agent_execution::console_agent(&session.launch).is_none();
                let prepare = || {
                    succeeded.map_err(model_unavailable)?;
                    let effective = execution_recipe.as_ref().unwrap_or(&session.launch);
                    if directory.is_none() {
                        directory = super::agent_execution::working_directory::for_launch(
                            &registry,
                            terminal_id,
                            &effective.working_directory,
                        )
                        .map_err(|message| {
                            ProtocolError::new(
                                ProtocolErrorCode::TerminalUnavailable,
                                message,
                                true,
                            )
                        })?
                        .map(|pin| (registry.clone(), pin));
                    }
                    if let Some((_, pin)) = &directory {
                        super::account_lifecycle::ensure_launch_at_directory(
                            shared,
                            &effective.working_directory,
                            execution_environment
                                .as_ref()
                                .map(|environment| &environment.0)
                                .unwrap_or(&effective.environment),
                            &crate::account::launch_credential_overrides(effective),
                            execution_environment.is_none(),
                            Some(&pin.directory),
                        )?;
                    }
                    let mut store = registry.lock().unwrap_or_else(|p| p.into_inner());
                    if let Some(owner) = owner {
                        store
                            .fresh_scoped_terminal_authority(source, owner)
                            .map_err(model_unavailable)?
                            .ok_or_else(|| {
                                super::agent_execution::terminals::used_terminal_id(terminal_id)
                            })
                    } else {
                        store
                            .fresh_terminal_authority(source, reservation_eligible)
                            .map_err(model_unavailable)
                    }
                };
                match prepare() {
                    Ok(authority) => authority,
                    Err(error) => {
                        shared
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .cancel_spawn(terminal_id);
                        return Err(error);
                    }
                }
            }
            Err(error) if owner.is_some() => {
                shared
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .cancel_spawn(terminal_id);
                return Err(model_unavailable(error));
            }
            Err(_) => Default::default(),
        }
    } else {
        Default::default()
    };
    let redraw = Arc::new(TerminalRedraw::new(
        Arc::downgrade(shared),
        terminal_id,
        redraw_notifier().cloned(),
    ));
    let config = TerminalConfig {
        agent_authority,
        console_startup_owner: (paired
            && crate::agent_execution::console_agent(&session.launch).is_some())
        .then(|| {
            shared
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .proof()
                .clone()
        }),
        columns: options.columns,
        rows: options.rows,
        cell_width_px: options.cell_width_px,
        cell_height_px: options.cell_height_px,
        max_scrollback_bytes: options.max_scrollback_bytes,
        initially_visible: options.initially_visible,
        theme: options.theme,
        execution_environment,
        adoption,
        holder_recovery,
        launch_directory: directory.as_ref().map(|(_, pin)| pin.directory.clone()),
        ..TerminalConfig::default()
    };
    let wake_redraw = Arc::clone(&redraw);
    let adopting = config.adoption.is_some();
    let install_options = options.clone();
    let install_environment = retained_environment.clone();
    let install_execution = execution_recipe.clone();
    let install_redraw = redraw.clone();
    let wake = move |wake: crate::terminal::TerminalWake| wake_redraw.publish(wake.generation);
    let install = |handle: &TerminalHandle| {
        if !adopting {
            return Ok(());
        }
        let mut state = shared.lock().unwrap_or_else(|p| p.into_inner());
        // This record, not the returned error, independently owns the
        // exact Handle before its thread may send CommitAdoption.
        state
            .install_startup_parent(
                subscriber,
                install_session,
                handle.clone(),
                false,
                install_execution,
                install_environment,
            )
            .map_err(|error| error.message)?;
        state
            .terminals
            .get_mut(&terminal_id)
            .expect("installed startup owner")
            .options = install_options;
        if !parked {
            state.startup_custody.insert(terminal_id);
        }
        let _ = install_redraw.worker.set(handle.downgrade());
        handle.set_event_observer(move |source, event| {
            install_redraw.record_event(source, event);
        });
        #[cfg(test)]
        if state.test_fail_startup_commit == Some(terminal_id) {
            handle.fail_startup_commit_after_ack_for_test();
        }
        #[cfg(test)]
        if state
            .test_checkpoint_failure_at
            .as_ref()
            .is_some_and(|(id, _)| *id == terminal_id)
        {
            let (_, path) = state.test_checkpoint_failure_at.take().unwrap();
            std::fs::rename(&path, path.with_extension("before-failure.json")).unwrap();
            std::fs::create_dir(&path).unwrap();
        }
        Ok(())
    };
    let result = if parked {
        TerminalHandle::spawn_parked_for_update(
            session.clone(),
            config,
            execution_recipe.clone(),
            wake,
            install,
        )
        .map(|(handle, promotion)| (handle, Some(promotion)))
    } else {
        TerminalHandle::spawn_with_execution_installed(
            session.clone(),
            config,
            execution_recipe.clone(),
            wake,
            install,
        )
        .map(|handle| (handle, None))
    };
    let (handle, promotion) = match result {
        Ok(started) => started,
        Err(crate::terminal::TerminalStartError::CustodyRetained { handle, message }) => {
            let mut state = shared.lock().unwrap_or_else(|p| p.into_inner());
            assert!(
                state
                    .terminals
                    .get(&terminal_id)
                    .is_some_and(|record| record.handle.same_worker(&handle)),
                "retained startup must already have its original parent owner"
            );
            state.retain_startup_recovery(format!(
                "Terminal {terminal_id} startup is unconfirmed: {message}"
            ));
            return Err(ProtocolError::new(
                ProtocolErrorCode::TerminalUnavailable,
                format!(
                    "Terminal startup retained original ownership; inspect/List and explicitly Close its original actor: {message}"
                ),
                false,
            ));
        }
        Err(error) => {
            let mut state = shared.lock().unwrap_or_else(|p| p.into_inner());
            if adopting {
                state.settle_startup_custody(&terminal_id);
                if state.remove_terminal_record(terminal_id).is_some()
                    && let Some(courier) = &state.mailbox
                {
                    courier.wake();
                }
            }
            drop(state);
            shared
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .cancel_spawn(terminal_id);
            return Err(ProtocolError::new(
                ProtocolErrorCode::TerminalUnavailable,
                error.to_string(),
                true,
            ));
        }
    };
    if let Some((registry, opened)) = &directory
        && let Err(error) = opened.started(registry)
    {
        tracing::warn!(%terminal_id, %error, "The agent's terminal directory was not recorded");
    }
    // Bind before publishing the Host record. Pre-binding captures are covered
    // by the initial Spawn snapshot and acknowledge below, never by an ID lookup.
    let _ = redraw.worker.set(handle.downgrade());
    let output_host = Arc::downgrade(shared);
    handle
        .set_output_observer(move |sequence| broadcast_output(&output_host, terminal_id, sequence));

    let redraw_handle = handle.clone();
    {
        let mut state = shared.lock().unwrap_or_else(|p| p.into_inner());
        if !adopting
            && let Err(error) = state.install_startup_parent(
                subscriber,
                registered_session,
                handle.clone(),
                false,
                execution_recipe.clone(),
                retained_environment,
            )
        {
            drop(state);
            let _ = handle.shutdown();
            return Err(error);
        }
        let record = state
            .terminals
            .get_mut(&terminal_id)
            .expect("installed original parent");
        record.options = options.clone();
        if execution_recipe.is_some() && record.set_resume_hint(session.resume_hint.as_deref()) {
            state.inventory_generation += 1;
        }
        state.publication_pending.insert(
            terminal_id,
            PendingPublication {
                handle: handle.clone(),
                source: original_reservation.unwrap_or_else(|| session.clone()),
                pane: pending_pane,
                original: if parked {
                    PublicationSource::AfterSelection
                } else {
                    PublicationSource::Observed(publication_source)
                },
                reservation: pending_reservation,
                #[cfg(target_os = "linux")]
                deferred_workspace,
            },
        );
    }
    let activity_wake = Arc::clone(
        &shared
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .agent_activity_wake,
    );
    redraw_handle.set_agent_process_observer(move || activity_wake.notify());
    redraw_handle.set_event_observer(move |handle, event| {
        redraw.record_event(handle, event);
    });

    if let Some(promotion) = promotion {
        #[cfg(target_os = "macos")]
        {
            let mut state = shared.lock().unwrap_or_else(|p| p.into_inner());
            let update = state
                .parked_update
                .as_mut()
                .expect("the installed update owns this terminal reservation");
            update.promotions.insert(terminal_id, promotion);
            let descriptor =
                DescriptorProjection::new(state.descriptor(0, terminal_id)?, &redraw_handle);
            drop(state);
            return Ok((descriptor.resolve_transcript(), redraw_handle));
        }
        #[cfg(not(target_os = "macos"))]
        {
            drop(promotion);
            unreachable!("only installed Darwin updates park terminal adoption");
        }
    }

    #[cfg(target_os = "linux")]
    if deferred_workspace {
        let mut state = shared.lock().unwrap_or_else(|p| p.into_inner());
        // The exact holder committed adoption. SQL is only needed to publish
        // its new binding; it cannot grant or revoke this worker's custody.
        state.settle_startup_custody(&terminal_id);
        let descriptor =
            DescriptorProjection::new(state.descriptor(0, terminal_id)?, &redraw_handle);
        drop(state);
        return Ok((descriptor.resolve_transcript(), redraw_handle));
    }

    let descriptor = match publish_installed_terminal(
        shared,
        subscriber,
        terminal_id,
        &handle,
        &options,
    ) {
        Ok(descriptor) => descriptor.resolve_transcript(),
        Err(error) => {
            // Starting has effects even when SQL refuses publication. Keep this
            // exact parent for inspect/explicit Close and an idempotent repair.
            tracing::warn!(%terminal_id, message=%error.message, "terminal source publication retained its original worker");
            return Err(error);
        }
    };
    Ok((descriptor, redraw_handle))
}

fn publish_installed_terminal(
    shared: &SharedHost,
    client: Option<ClientId>,
    id: TerminalId,
    expected: &TerminalHandle,
    options: &TerminalSpawnOptions,
) -> Result<DescriptorProjection, ProtocolError> {
    let writer = super::workspace::writer(shared);
    #[cfg(test)]
    let writer = writer.ok();
    #[cfg(not(test))]
    let writer = Some(writer?);
    let mut registry = writer
        .as_ref()
        .map(|w| w.lock().unwrap_or_else(|p| p.into_inner()));
    #[cfg(target_os = "macos")]
    let reads_selected_source = shared
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .publication_pending
        .get(&id)
        .is_some_and(|pending| {
            pending.handle.same_worker(expected)
                && matches!(pending.original, PublicationSource::AfterSelection)
        });
    #[cfg(target_os = "macos")]
    let selected_source = if reads_selected_source {
        registry
            .as_deref()
            .map(|registry| registry.terminal_publication_source(id))
            .transpose()
            .map_err(model_unavailable)?
            .flatten()
    } else {
        None
    };
    #[cfg(not(target_os = "macos"))]
    let selected_source = None;
    // Writer admission precedes resident serialization, including repair.
    let sql = registry
        .as_deref_mut()
        .map(|r| r.source_admission())
        .transpose()
        .map_err(model_unavailable)?;
    let mut state = shared.lock().unwrap_or_else(|p| p.into_inner());
    let pending = state
        .publication_pending
        .get(&id)
        .filter(|p| p.handle.same_worker(expected))
        .ok_or_else(|| not_found(id))?;
    let original = match pending.original {
        PublicationSource::Observed(original) => original,
        PublicationSource::AfterSelection => selected_source,
    };
    let pane = pending.pane;
    if let (Some(reservation), Some(sql)) = (&pending.reservation, &sql) {
        reservation.validate(sql)?;
    }
    if state.shutting_down
        || state.ordinary_exit_cleanup_pending()
        || !state
            .terminals
            .get(&id)
            .is_some_and(|r| r.handle.same_worker(expected))
    {
        return Err(not_found(id));
    }
    let canonical = state.descriptor_as(false, id)?.session;
    let basis = crate::workspace_model::views::TerminalRemovalBasis::Worker {
        owner: state.proof().clone(),
        instance: expected.execution_instance(),
    };
    let started = std::time::Instant::now();
    let (permit, edges) = match sql {
        Some(sql) => {
            sql.publish(&canonical, &basis, pane, original)
                .map_err(|error| match error {
                    super::model::EditError::RemovalConflict
                    | super::model::EditError::SourceConflict => pending_save_conflict(),
                    error => model_unavailable(error.into()),
                })?
        }
        #[cfg(test)]
        None => (
            super::model::terminal_sources::PublishedTerminal::fixture(),
            Vec::new(),
        ),
        #[cfg(not(test))]
        None => return Err(missing_registry()),
    };
    tracing::debug!(target: "cagents::pane_open", stage = "terminal_published", terminal = %id, elapsed_us = started.elapsed().as_micros());
    let _permit = permit;
    state
        .published_terminal_workers
        .observe(id, expected.execution_instance());
    if let Some(client) = client {
        // Until now the spawning client was attached hidden, so a redraw or
        // another client may have hidden the worker meanwhile. Apply the
        // published visibility as `attach` does, or a hidden worker captures
        // nothing more until it exits.
        let old_visibility = state.subscriptions.visibility(id);
        state.subscriptions.attach(
            client,
            id,
            if options.initially_visible {
                TerminalVisibility::Visible
            } else {
                TerminalVisibility::Hidden
            },
        );
        let new_visibility = state.subscriptions.visibility(id);
        if old_visibility != new_visibility {
            expected.set_host_visibility(new_visibility);
        }
        state.rearm_output(client, id);
        state.publish_worker(client, id);
    }
    let descriptor =
        DescriptorProjection::new(state.descriptor(client.unwrap_or(0), id)?, expected);
    for (edit, receipt) in edges {
        state.announce_model_edit(0, receipt.sequence, &edit, &receipt.effects);
    }
    state.publication_pending.remove(&id);
    state.settle_startup_custody(&id);
    // Spawn/attachment responses carry the initial grid. A persistence-only
    // retry returns Accepted and grants no new snapshot acknowledgement.
    if client.is_some() {
        expected.acknowledge_redraw(expected.generation());
    }
    Ok(descriptor)
}

pub(crate) fn send_error(error: TerminalSendError) -> ProtocolError {
    match error {
        TerminalSendError::Full => ProtocolError::new(
            ProtocolErrorCode::QueueFull,
            "the terminal command queue is full",
            true,
        ),
        TerminalSendError::Closed => ProtocolError::terminal_input_worker_closed(),
        TerminalSendError::PasteTooLarge(bytes) => ProtocolError::new(
            ProtocolErrorCode::InvalidRequest,
            format!(
                "terminal paste of {bytes} bytes exceeds the {}-byte limit",
                crate::terminal_ipc::MAX_INPUT_BYTES
            ),
            false,
        ),
    }
}

fn validate_launch(session: &TerminalSession) -> Result<(), ProtocolError> {
    if session.launch.program.is_empty() {
        return Err(ProtocolError::new(
            ProtocolErrorCode::InvalidRequest,
            "the launch program must not be empty",
            false,
        ));
    }
    if !session.launch.working_directory.is_absolute() {
        return Err(ProtocolError::new(
            ProtocolErrorCode::InvalidRequest,
            "the launch working directory must be absolute",
            false,
        ));
    }
    Ok(())
}

fn validate_spawn_options(options: &TerminalSpawnOptions) -> Result<(), ProtocolError> {
    if !(1..=1000).contains(&options.columns)
        || !(1..=500).contains(&options.rows)
        || !(1..=4096).contains(&options.cell_width_px)
        || !(1..=4096).contains(&options.cell_height_px)
        || options.max_scrollback_bytes > TerminalConfig::MAX_SCROLLBACK_BYTES
    {
        return Err(ProtocolError::new(
            ProtocolErrorCode::InvalidRequest,
            "terminal dimensions or scrollback are outside supported bounds",
            false,
        ));
    }
    Ok(())
}

fn broadcast_output(host: &Weak<HostLock>, terminal_id: TerminalId, sequence: u64) {
    let Some(host) = host.upgrade() else { return };
    let mut state = host.lock().unwrap_or_else(|error| error.into_inner());
    let HostState {
        proof,
        subscriptions,
        clients,
        terminals,
        ..
    } = &mut *state;
    let Some(subscribers) = subscriptions.by_terminal.get(&terminal_id) else {
        return;
    };
    let mut needs_output = false;
    for (&client, &visibility) in subscribers {
        if visibility == TerminalVisibility::Visible {
            continue;
        }
        let Some(observation) = subscriptions.output.get_mut(&(client, terminal_id)) else {
            continue;
        };
        if observation.notified {
            continue;
        }
        if sequence > observation.after_sequence
            && let Some(delivery) = clients.get(&client)
        {
            observation.notified = delivery
                .push(Outbound::broadcast(
                    proof,
                    ServerMessage::TerminalObserved {
                        terminal_id,
                        epoch: observation.epoch,
                    },
                ))
                .is_ok();
        }
        needs_output |= !observation.notified;
    }
    if let Some(record) = terminals.get(&terminal_id) {
        if needs_output {
            record.handle.observe_next_output();
        } else {
            record.handle.stop_observing_output();
        }
    }
}

type RedrawSender = crossbeam_channel::Sender<Weak<TerminalRedraw>>;

/// One sleeping dispatcher for steady-state redraws, separate from terminal events.
fn redraw_notifier() -> Option<&'static RedrawSender> {
    static NOTIFIER: OnceLock<Option<RedrawSender>> = OnceLock::new();
    NOTIFIER
        .get_or_init(|| {
            // Live workers need at most one slot each. Cap retired tickets
            // too, in case terminals churn while delivery is delayed.
            let (send, pending) = crossbeam_channel::bounded::<Weak<TerminalRedraw>>(MAX_TERMINALS);
            match thread::Builder::new()
                .name("terminal-redraw".into())
                .spawn(move || {
                    for redraw in pending {
                        if let Some(redraw) = redraw.upgrade() {
                            redraw.deliver_pending();
                        }
                    }
                }) {
                Ok(_) => Some(send),
                Err(error) => {
                    tracing::warn!(%error, "terminal redraws will run synchronously");
                    None
                }
            }
        })
        .as_ref()
}

/// Binds redraw wakes before Host publication without a strong callback cycle.
struct TerminalRedraw {
    host: Weak<HostLock>,
    terminal_id: TerminalId,
    worker: OnceLock<crate::terminal::WeakTerminalHandle>,
    pending_generation: AtomicU64,
    notifier: Option<RedrawSender>,
}

impl TerminalRedraw {
    fn new(host: Weak<HostLock>, terminal_id: TerminalId, notifier: Option<RedrawSender>) -> Self {
        Self {
            host,
            terminal_id,
            worker: OnceLock::new(),
            pending_generation: AtomicU64::new(0),
            notifier,
        }
    }

    fn publish(self: &Arc<Self>, generation: u64) {
        if generation == 0 || self.worker.get().is_none() {
            return;
        }
        // Queue one weak ticket for this worker. A newer wake can replace a
        // queued generation, or enqueue another ticket while it is delivered.
        if self
            .pending_generation
            .fetch_max(generation, Ordering::AcqRel)
            == 0
            && self
                .notifier
                .as_ref()
                .is_none_or(|send| send.try_send(Arc::downgrade(self)).is_err())
        {
            // A full or unavailable dispatcher falls back to synchronous
            // delivery. This wake is needed to return the worker's credit.
            self.deliver_pending();
        }
    }

    fn deliver_pending(&self) {
        let generation = self.pending_generation.swap(0, Ordering::AcqRel);
        if generation != 0
            && let Some(worker) = self.worker.get().and_then(|worker| worker.upgrade())
        {
            self.broadcast(generation, &worker, Recipients::Acknowledged);
        }
    }

    fn broadcast(&self, generation: u64, worker: &TerminalHandle, recipients: Recipients) {
        // A visual callback can fail without taking down the dispatcher or
        // dropping a terminal event that still needs to be recorded.
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            broadcast_redraw_to(&self.host, self.terminal_id, generation, worker, recipients);
        }));
    }

    fn record_event(self: &Arc<Self>, worker: &TerminalHandle, event: TerminalEvent) {
        let completed = matches!(
            event,
            TerminalEvent::Completed { .. } | TerminalEvent::CompletedWithoutStatus
        );
        let retires_surface = match &event {
            TerminalEvent::Exited {
                exit_code, signal, ..
            } => *exit_code != 0 || signal.is_some(),
            _ => completed,
        };
        if retires_surface {
            // The published grid may still have a queued visual wake. Give
            // visible readers its frame before the event can hibernate their
            // surface. A clean root exit leaves presentation active. A
            // subscriber still drawing its last frame gets this one too: it
            // stops acknowledging once its surface retires.
            self.broadcast(worker.generation(), worker, Recipients::Final);
        }
        record_event_from(&self.host, self.terminal_id, event, Some(worker));
        if completed {
            // Keep the follow-up wake for view changes during completion.
            self.publish(worker.generation());
        }
    }
}

/// How long one redraw broadcast holds the host lock, for the opt-in
/// `cagents::terminal_pipeline` trace. Disabled, it reads no clock.
struct HostHold {
    enabled: bool,
    since: Option<Instant>,
    held: Duration,
}

impl HostHold {
    fn new() -> Self {
        Self {
            enabled: tracing::enabled!(target: "cagents::terminal_pipeline", tracing::Level::TRACE),
            since: None,
            held: Duration::ZERO,
        }
    }

    fn acquired(&mut self) {
        if self.enabled {
            self.since = Some(Instant::now());
        }
    }

    fn released(&mut self) {
        if let Some(since) = self.since.take() {
            self.held += since.elapsed();
        }
    }

    /// Records one sample, the total hold, per broadcast that queued at least
    /// one frame. Broadcasts that queued only notifications or a Hide are not
    /// sampled.
    fn report(&self, queued_frames: usize) {
        if self.enabled && queued_frames > 0 {
            tracing::trace!(target: "cagents::terminal_pipeline", stage = "redraw_host_lock",
                elapsed_ns = self.held.as_nanos() as u64, frames = queued_frames);
        }
    }
}

/// Publishes a repaint to every visible subscriber of this exact worker.
///
/// A subscriber for which the daemon already recorded the exact capture it last
/// delivered receives the repaint itself, diff-encoded against that capture,
/// rather than a `Redraw` notification the client would have to answer with a
/// `ClientRequest::Snapshot` naming the very base the daemon already knew. That
/// request carried no information and cost a socket round trip on every frame,
/// so steady-state frame rate was set by IPC latency instead of by work.
/// `Redraw` remains the message for a subscriber with no recorded base — attach,
/// resume and reveal still fetch a full grid through the request path.
///
/// The worker's capture credit is shared: it captures again once any visible
/// subscriber acknowledges, so the fastest one sets the pace. Each subscriber
/// still holds at most one unacknowledged frame. A redraw skips a subscriber
/// that has not acknowledged the last frame it was sent, and its
/// acknowledgement brings it the current screen ([`acknowledge_redraw`]). A
/// slow subscriber beside a fast one, such as a device window over ssh beside
/// the phone, so skips frames instead of filling its delivery queue with
/// frames that cannot be coalesced until the daemon disconnects it.
///
/// Building wire rows copies every changed cell, and every cell of a full
/// repaint, once per subscriber. That work happens outside the host lock,
/// which every client request, chat actor and scheduler shares. The lock is
/// taken twice: [`plan_redraw`] validates the worker, reads visibility and
/// each subscriber's base, and [`commit_redraw`] queues each frame only if
/// nothing presented that subscriber in between. Recording a frame as sent
/// and queuing it happen under one hold, so the queue holds frames in the
/// order they were recorded and every delta is relative to the frame queued
/// before it.
#[cfg(test)]
fn broadcast_redraw(
    host: &Weak<HostLock>,
    terminal_id: TerminalId,
    generation: u64,
    worker: &TerminalHandle,
) {
    broadcast_redraw_to(
        host,
        terminal_id,
        generation,
        worker,
        Recipients::Acknowledged,
    );
}

/// Which visible subscribers a redraw broadcast may send a frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Recipients {
    /// Each subscriber that acknowledged the last frame it was sent.
    Acknowledged,
    /// Every subscriber: the last screen before an exit retires surfaces.
    Final,
    /// Only this subscriber, which just acknowledged the frame it held while
    /// a redraw skipped it.
    Owed(ClientId),
}

fn broadcast_redraw_to(
    host: &Weak<HostLock>,
    terminal_id: TerminalId,
    generation: u64,
    worker: &TerminalHandle,
    recipients: Recipients,
) {
    let Some(host) = host.upgrade() else {
        return;
    };
    let mut hold = HostHold::new();
    let planned = {
        let mut state = host.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        hold.acquired();
        let planned = plan_redraw(&mut state, terminal_id, generation, worker, recipients);
        hold.released();
        planned
    };
    if planned.is_empty() {
        return;
    }
    let encoded = planned
        .into_iter()
        .map(PlannedFrame::encode)
        .collect::<Vec<_>>();
    let committed = {
        let mut state = host.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        hold.acquired();
        let committed = commit_redraw(&mut state, terminal_id, worker, encoded);
        hold.released();
        committed
    };
    hold.report(committed.queued);
    // Dropped here, outside the lock: the replaced bases free the rows only
    // they still referenced, and refused frames free their wire rows.
    drop(committed);
}

/// Settles a subscriber's `AcknowledgeRedraw`. One host hold records it; the
/// worker's capture credit is returned after releasing the lock, since that
/// may wake the host synchronously. A subscriber a redraw skipped while this
/// frame was in flight is then sent the current screen, as a delta against
/// the frame it just acknowledged.
pub(in crate::host) fn acknowledge_redraw(
    host: &SharedHost,
    client_id: ClientId,
    terminal_id: TerminalId,
    generation: u64,
) -> Result<(), ProtocolError> {
    let acknowledgement = host
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .acknowledge_redraw(client_id, terminal_id, generation)?;
    let presentation::RedrawAcknowledgement {
        handle,
        source,
        owed,
    } = acknowledgement;
    handle.acknowledge_redraw(source);
    if owed {
        // As on the redraw dispatcher, a failed visual callback must not take
        // down the connection that acknowledged.
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            broadcast_redraw_to(
                &Arc::downgrade(host),
                terminal_id,
                handle.generation(),
                &handle,
                Recipients::Owed(client_id),
            );
        }));
    }
    Ok(())
}

/// A repaint whose subscriber state was read under the host lock, to be
/// encoded outside it.
struct PlannedFrame {
    client_id: ClientId,
    delivery: Arc<DeliveryQueue>,
    /// The viewport's identity and geometry when planned. Presentation
    /// revisions can repeat across attachments to the same worker.
    viewport_epoch: u64,
    /// The subscriber's presentation revision when planned.
    revision: u64,
    /// The worker generation `projected` was captured at.
    source: u64,
    /// The capture, numbered with the subscriber's presentation revision.
    projected: Arc<RenderSnapshot>,
    /// The frame this subscriber was last recorded as sent.
    recorded: Option<Arc<RenderSnapshot>>,
    /// Whether `recorded` is known to be queued ahead of this frame, and so
    /// can be its delta base.
    delta: bool,
}

struct EncodedFrame {
    planned: PlannedFrame,
    wire: TerminalSnapshot,
}

impl PlannedFrame {
    /// Builds the wire frame. Pure: both snapshots are immutable.
    fn encode(self) -> EncodedFrame {
        let wire = match &self.recorded {
            Some(base) if self.delta => TerminalSnapshot::diff(&self.projected, base),
            _ => TerminalSnapshot::full(&self.projected),
        };
        EncodedFrame {
            planned: self,
            wire,
        }
    }
}

/// The first hold of a redraw broadcast. Returns the frames to encode; every
/// other outcome is settled here.
fn plan_redraw(
    state: &mut HostState,
    terminal_id: TerminalId,
    generation: u64,
    worker: &TerminalHandle,
    recipients: Recipients,
) -> Vec<PlannedFrame> {
    // Retirement does not drain queued callbacks. Validate the original
    // worker under the same lock as visibility and viewport work; an earlier
    // identity check could race a same-ID replacement.
    if !state
        .terminals
        .get(&terminal_id)
        .is_some_and(|record| record.handle.same_worker(worker))
    {
        return Vec::new();
    }
    let visible = state
        .subscriptions
        .by_terminal
        .get(&terminal_id)
        .into_iter()
        .flat_map(|clients| clients.iter())
        .filter(|(_, visibility)| **visibility == TerminalVisibility::Visible)
        .map(|(client_id, _)| *client_id)
        .collect::<Vec<_>>();
    if visible.is_empty() {
        // Requested under the lock, as attachment and reveal changes are, so
        // a newer request from either always replaces this one.
        if state.subscriptions.visibility(terminal_id) == TerminalVisibility::Hidden {
            worker.set_host_visibility(TerminalVisibility::Hidden);
        }
        return Vec::new();
    }
    let proof = state.proof_handle();
    // The identity check above makes this the record's own published capture.
    let capture = worker.snapshot();
    let mut planned = Vec::new();
    for client_id in visible {
        if let Recipients::Owed(owed) = recipients
            && owed != client_id
        {
            continue;
        }
        // A closed connection refuses every frame. Building one for it would
        // only free it under the commit's hold.
        let Some(delivery) = state
            .clients
            .get(&client_id)
            .filter(|delivery| !delivery.is_closed())
            .cloned()
        else {
            continue;
        };
        let key = (client_id, terminal_id);
        let mut revision = state.presentation_observed(client_id, terminal_id, generation);
        let Subscriptions {
            viewports, sent, ..
        } = &mut state.subscriptions;
        let Some(view) = viewports.get_mut(&key) else {
            continue;
        };
        let direct = !capture.detached
            && capture.scroll.offset == capture.scroll.max_offset()
            && view.scrolled().is_none()
            && view.size.is_none_or(|size| size.rows == capture.rows);
        if !direct {
            let _ = delivery.push(Outbound::broadcast(
                &proof,
                ServerMessage::Redraw {
                    terminal_id,
                    generation: revision,
                },
            ));
            continue;
        }
        let recorded = sent.get(&key);
        if recorded.is_some_and(|sent| sent.snapshot.generation >= revision) {
            // The subscriber was already sent a frame with this number; it
            // drops another. A stale wake carries nothing newer. A newer
            // capture under an old wake needs a number of its own, or it
            // would be recorded as sent while the subscriber discards it.
            if view.acknowledged_source == capture.generation {
                continue;
            }
            view.advance(capture.generation);
            revision = view.revision;
        }
        // One frame in flight per subscriber. Snapshots cannot be coalesced
        // in its delivery queue, so pushing every capture the fastest
        // subscriber paces would overflow a slower one.
        if recipients != Recipients::Final
            && recorded.is_some_and(|sent| sent.snapshot.generation > view.acknowledged)
        {
            view.owed = true;
            continue;
        }
        let mut projected = (*capture).clone();
        projected.generation = revision;
        planned.push(PlannedFrame {
            client_id,
            delivery,
            viewport_epoch: view.epoch,
            revision,
            source: capture.generation,
            projected: Arc::new(projected),
            recorded: recorded.map(|sent| Arc::clone(&sent.snapshot)),
            delta: recorded.is_some_and(|sent| sent.queued),
        });
    }
    planned
}

/// What a commit queued, and what it no longer needs. The caller drops it
/// after releasing the lock.
struct Committed {
    queued: usize,
    /// Each planned frame's recorded base, now replaced or abandoned.
    bases: Vec<Option<Arc<RenderSnapshot>>>,
    /// Frames refused because their subscriber changed or left.
    refused: Vec<EncodedFrame>,
}

/// The second hold of a redraw broadcast: queues each encoded frame whose
/// subscriber is still exactly as planned, and records it as sent.
///
/// A subscriber presented in between — a resize, scroll, snapshot reply,
/// reveal, or a concurrent broadcast's frame — gets a `Redraw` at its current
/// revision instead. The frame would be numbered or based on a presentation
/// the subscriber no longer has; the notification lets it fetch the current
/// one through the request path.
fn commit_redraw(
    state: &mut HostState,
    terminal_id: TerminalId,
    worker: &TerminalHandle,
    frames: Vec<EncodedFrame>,
) -> Committed {
    let mut committed = Committed {
        queued: 0,
        bases: Vec::with_capacity(frames.len()),
        refused: Vec::new(),
    };
    // A same-ID replacement may have been installed while encoding. Nothing
    // from the retired worker may reach its subscribers.
    if !state
        .terminals
        .get(&terminal_id)
        .is_some_and(|record| record.handle.same_worker(worker))
    {
        committed.refused = frames;
        return committed;
    }
    let proof = state.proof_handle();
    let HostState {
        subscriptions,
        clients,
        ..
    } = state;
    for frame in frames {
        let planned = &frame.planned;
        let key = (planned.client_id, terminal_id);
        let still_visible = subscriptions
            .by_terminal
            .get(&terminal_id)
            .and_then(|subscribers| subscribers.get(&planned.client_id))
            == Some(&TerminalVisibility::Visible);
        let same_connection = clients
            .get(&planned.client_id)
            .is_some_and(|current| Arc::ptr_eq(current, &planned.delivery))
            && !planned.delivery.is_closed();
        let unchanged_base = match (subscriptions.sent.get(&key), &planned.recorded) {
            (Some(sent), Some(recorded)) => Arc::ptr_eq(&sent.snapshot, recorded),
            (None, None) => true,
            _ => false,
        };
        let current_view = subscriptions
            .viewports
            .get_mut(&key)
            .filter(|_| still_visible && same_connection);
        match current_view {
            Some(view)
                if view.epoch == planned.viewport_epoch
                    && view.revision == planned.revision
                    && unchanged_base =>
            {
                let EncodedFrame { planned, wire } = frame;
                view.acknowledged_source = planned.source;
                subscriptions.record_sent(planned.client_id, terminal_id, planned.projected, true);
                let _ = planned.delivery.push(Outbound::broadcast(
                    &proof,
                    ServerMessage::Snapshot {
                        terminal_id,
                        snapshot: wire,
                    },
                ));
                committed.queued += 1;
                committed.bases.push(planned.recorded);
            }
            Some(view) => {
                let _ = planned.delivery.push(Outbound::broadcast(
                    &proof,
                    ServerMessage::Redraw {
                        terminal_id,
                        generation: view.revision,
                    },
                ));
                committed.refused.push(frame);
            }
            None => committed.refused.push(frame),
        }
    }
    committed
}

#[cfg(test)]
pub(in crate::host) fn record_event(
    host: &Weak<HostLock>,
    terminal_id: TerminalId,
    event: TerminalEvent,
) {
    record_event_from(host, terminal_id, event, None);
}
fn record_event_from(
    host: &Weak<HostLock>,
    terminal_id: TerminalId,
    event: TerminalEvent,
    worker: Option<&TerminalHandle>,
) {
    let Some(host) = host.upgrade() else {
        return;
    };
    let recipient = match &event {
        TerminalEvent::SearchResults { owner, .. } => *owner,
        _ => None,
    };
    let completed_without_status = matches!(event, TerminalEvent::CompletedWithoutStatus);
    let completed = completed_without_status || matches!(event, TerminalEvent::Completed { .. });
    let wire_event = WireTerminalEvent::from(event);
    let (proof, sequence, deliveries, wake_exit) = {
        let mut state = host.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let client_ids = state.subscriptions.clients(terminal_id);
        let proof = state.proof_handle();
        let Some(record) = state.terminals.get_mut(&terminal_id) else {
            return;
        };
        if worker.is_some_and(|worker| !record.handle.same_worker(worker)) {
            return;
        }
        let mut ownership_changed = match &wire_event {
            WireTerminalEvent::ResumeHintChanged { hint } => {
                record.set_resume_hint(hint.as_deref())
            }
            _ => false,
        };
        record.event_sequence = record.event_sequence.saturating_add(1);
        let sequence = record.event_sequence;
        // A spinner retitles the terminal several times a second; only a
        // change in what the title calls its agent reaches the phone.
        let mut agent_renamed = false;
        if let WireTerminalEvent::TitleChanged { title } = &wire_event {
            let before = record.agent_terminal_title().map(str::to_owned);
            record.display_title = Some(
                title
                    .chars()
                    .take(crate::terminal_ipc::MAX_TERMINAL_TITLE_CHARACTERS)
                    .collect(),
            );
            agent_renamed = record.agent_terminal_title() != before.as_deref();
        }
        if let WireTerminalEvent::ConversationTitleChanged { title } = &wire_event {
            if title.is_empty() {
                // The provider now reports an unnamed conversation. A newly
                // attached window must not suggest the former name again.
                record.conversation_title = None;
                record.events.retain(|(_, event)| {
                    !matches!(event, WireTerminalEvent::ConversationTitleChanged { .. })
                });
            } else {
                record.conversation_title = Some((sequence, title.clone()));
            }
        }
        if let WireTerminalEvent::WorkingDirectoryChanged { path } = &wire_event {
            record.working_directory = Some((sequence, path.clone()));
        }
        let provider_changed = match &wire_event {
            WireTerminalEvent::AgentActivityChanged { activity } => {
                let provider = activity.as_ref().map(|activity| activity.provider);
                std::mem::replace(&mut record.agent_provider, provider) != provider
            }
            _ => false,
        };
        let exit = if let WireTerminalEvent::Exited {
            exit_code, signal, ..
        } = &wire_event
        {
            Some(TerminalExit {
                code: signal
                    .is_none()
                    .then(|| i32::try_from(*exit_code).ok())
                    .flatten(),
                signal: signal.clone(),
                occurred_at_unix_ms: unix_time_ms(),
            })
        } else if completed_without_status {
            record.handle.completed_without_status().cloned()
        } else {
            None
        };
        let root_ended = exit.is_some();
        if let Some(exit) = exit {
            ownership_changed = true;
            record.running = false;
            record.last_exit = Some(exit);
        }
        if !matches!(
            wire_event,
            WireTerminalEvent::ClipboardText { .. } | WireTerminalEvent::SearchResults { .. }
        ) {
            record.events.push_back((sequence, wire_event.clone()));
        }
        while record.events.len() > EVENT_REPLAY_CAPACITY {
            record.events.pop_front();
        }
        if ownership_changed {
            state.inventory_generation += 1;
        }
        if completed
            || agent_renamed
            || matches!(
                wire_event,
                WireTerminalEvent::ConversationTitleChanged { .. }
                    | WireTerminalEvent::WorkingDirectoryChanged { .. }
                    | WireTerminalEvent::AgentActivityChanged { .. }
                    | WireTerminalEvent::Exited { .. }
            )
        {
            state.mobile_sessions_changed();
        }
        let deliveries = client_ids
            .into_iter()
            .filter(|client_id| recipient.is_none_or(|owner| owner == *client_id))
            .filter_map(|client_id| state.clients.get(&client_id).cloned())
            .collect::<Vec<_>>();
        // This observer is already installed before adoption commit. It
        // covers natural completion even when later publication failed, and
        // a restored original has no local child-reaper reservation to wake.
        let wake_exit = state.ordinary_exit_cleanup_pending && worker.is_some() && completed;
        if root_ended || matches!(wire_event, WireTerminalEvent::AgentActivityChanged { .. }) {
            state.tally_updates.notify_one();
        }
        // The exact worker's provider can now receive inbox attention, or
        // its departure can leave a single live member of a lineage.
        if (provider_changed || completed)
            && let Some(courier) = &state.mailbox
        {
            courier.wake();
        }
        (proof, sequence, deliveries, wake_exit)
    };
    if wake_exit {
        crate::daemon::wake();
    }
    publish(&proof, deliveries.iter().map(Arc::as_ref), || {
        ServerMessage::Event {
            terminal_id,
            sequence,
            event: wire_event,
        }
    });
}

fn unix_time_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| i64::try_from(duration.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or_default()
}

fn not_found(terminal_id: TerminalId) -> ProtocolError {
    ProtocolError::new(
        ProtocolErrorCode::TerminalNotFound,
        format!("terminal {terminal_id} was not found"),
        false,
    )
}

#[cfg(test)]
mod bounded_input_upgrade_tests;
#[cfg(test)]
mod native_upgrade_tests;
#[cfg(test)]
mod redraw_identity_tests;
#[cfg(test)]
mod redraw_ordering_tests;
#[cfg(test)]
mod relaunch_lineage_tests;
// Linux only: its fixture pins each child by pidfd and reads its state and
// working directory from `/proc`.
#[cfg(all(test, target_os = "linux"))]
mod retained_child_shutdown_tests;
#[cfg(test)]
mod strict_upgrade_tests;

#[cfg(test)]
pub(super) mod tests;
