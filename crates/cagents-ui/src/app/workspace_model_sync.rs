//! Mirrors the daemon's shared sidebar model into this window's own store.
//!
//! The daemon owns shared membership and descriptors; this window retains its
//! local presentation and pending intentions. One thread watches the model
//! and hosted terminal inventory, and another publishes this window's mutations. Neither runs on the UI
//! thread, because a redraw must not wait on a daemon that may not be running.

use super::*;
use super::{
    shared_views::{CheckoutRefusal, SavedCheckoutWait},
    terminal_adoption::InventoryObservation,
};
use crate::control::{ControlClient, ControlError, ModelEdge, WindowObservation, WindowWatch};
use crate::model::{ChannelId, ProjectChannel};
use crate::workspace_model::{
    ModelChannel, ModelEdit, ModelProject, NO_REGISTRY, PENDING_ORDINAL, WorkspaceModel,
    canonical_repository,
    delta::{EditEffects, EditReceipt, Mirror, ViewChanges},
    project_order_after,
};

/// Channel positions and membership during one adoption pass. Settled panes
/// compare their current placement without walking each channel's entire strip.
struct ManagedChannels {
    positions: HashMap<ChannelId, usize>,
    owners: HashMap<CardId, ChannelId>,
}

impl ManagedChannels {
    fn new(channels: &[ProjectChannel]) -> Self {
        let positions = channels
            .iter()
            .enumerate()
            .map(|(index, channel)| (channel.id, index))
            .collect();
        let owners = channels
            .iter()
            .flat_map(|channel| channel.cards.iter().map(|&card| (card, channel.id)))
            .collect();
        Self { positions, owners }
    }
}

/// The window's mirror, with a revision for the canonical view inputs.
/// A delayed receipt can install a newer view at the same registry watermark.
#[derive(Debug)]
pub(super) struct WindowModel {
    model: WorkspaceModel,
    views_revision: u64,
}

impl WindowModel {
    pub(super) fn views_revision(&self) -> u64 {
        self.views_revision
    }

    pub(super) fn observes_registry(&self, identity: uuid::Uuid) -> bool {
        identity != NO_REGISTRY && self.identity == identity
    }

    #[cfg(test)]
    pub(super) fn into_model(self) -> WorkspaceModel {
        self.model
    }
}

impl Default for WindowModel {
    fn default() -> Self {
        WorkspaceModel::default().into()
    }
}

impl From<WorkspaceModel> for WindowModel {
    fn from(model: WorkspaceModel) -> Self {
        Self {
            model,
            views_revision: crate::revision::next_revision(),
        }
    }
}

impl std::ops::Deref for WindowModel {
    type Target = WorkspaceModel;

    fn deref(&self) -> &Self::Target {
        &self.model
    }
}

impl std::ops::DerefMut for WindowModel {
    fn deref_mut(&mut self) -> &mut Self::Target {
        // A general mutable borrow can replace any view. The edge installer
        // narrows this to the canonical rows it actually changed.
        self.views_revision = crate::revision::next_revision();
        &mut self.model
    }
}

#[cfg(test)]
impl PartialEq<WorkspaceModel> for WindowModel {
    fn eq(&self, other: &WorkspaceModel) -> bool {
        **self == *other
    }
}

#[cfg(test)]
mod observer_tests;
#[cfg(feature = "development")]
mod terminal_creation_fixture;

/// How long a thread waits before reconnecting.
///
/// A window can open before any daemon exists, and the daemon can be replaced
/// under it. Neither is an error, so the threads retry rather than giving up -
/// and slowly, because a reconnection re-reads the whole model and therefore
/// cannot miss anything by being late.
const RECONNECT_DELAY: Duration = Duration::from_secs(2);

/// How long an observer waits between connection attempts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Reconnect {
    first: Duration,
    longest: Duration,
}

impl Reconnect {
    /// The primary's daemon is this window's own: it is asked again at a
    /// steady pace, however long it has been away.
    const PRIMARY: Self = Self {
        first: RECONNECT_DELAY,
        longest: RECONNECT_DELAY,
    };

    /// Another device can be asleep or off the network for hours. Each
    /// failed attempt doubles the wait, up to a minute, so a window showing
    /// several such devices doesn't keep opening connections to them.
    const DEVICE: Self = Self {
        first: RECONNECT_DELAY,
        longest: Duration::from_secs(60),
    };

    /// The wait after `failures` attempts in a row found no daemon.
    fn after(self, failures: u32) -> Duration {
        self.first
            .saturating_mul(1 << failures.saturating_sub(1).min(16))
            .min(self.longest)
    }
}

/// How long after its first send a pane change may still be resent. The daemon
/// remembers an applied operation for a week (`OPERATION_RETENTION`) so a
/// resend whose reply was lost is recognized as done; a change older than this
/// is never resent, so it can never outlive that memory and apply twice, even
/// across a week-long suspend or a clock a few days off. The window reconciles
/// from the daemon's model instead, as for any refused change.
const REPLAY_LIMIT: Duration = Duration::from_secs(24 * 60 * 60);

/// An edit taken from the window, and when it was first sent.
type Unsent = (ModelRequest, std::time::SystemTime);

/// Local publication identity never crosses the daemon protocol. A scope may
/// be seeded again before an earlier receipt reaches the UI.
#[derive(Debug, Clone)]
pub(super) struct ModelRequest {
    pub(super) edit: ModelEdit,
    pub(super) seed_attempt: Option<uuid::Uuid>,
    pub(super) reopen: Option<Arc<ProjectReopen>>,
    pub(super) device_project_pick: Option<Arc<DeviceProjectPick>>,
    saved_checkout_attempt: Option<uuid::Uuid>,
    placement_close: Option<(uuid::Uuid, Box<crate::workspace_model::views::Pane>)>,
    close_committed_at: Option<std::time::SystemTime>,
    may_have_been_sent: bool,
    peer_presentation_retry: bool,
    #[cfg(feature = "development")]
    fixture_unchanged_edge: bool,
}

impl From<ModelEdit> for ModelRequest {
    fn from(edit: ModelEdit) -> Self {
        let seed_attempt = matches!(&edit, ModelEdit::SeedView { .. }).then(uuid::Uuid::new_v4);
        Self {
            edit,
            seed_attempt,
            reopen: None,
            device_project_pick: None,
            saved_checkout_attempt: None,
            placement_close: None,
            close_committed_at: None,
            may_have_been_sent: false,
            peer_presentation_retry: false,
            #[cfg(feature = "development")]
            fixture_unchanged_edge: false,
        }
    }
}

/// The picker’s original close observation and cancellation for a queued
/// reopen. Reconnects and retries leave this observation unchanged.
#[derive(Debug)]
pub struct ProjectReopen {
    pub(super) observed_close: crate::workspace_model::ProjectCloseObservation,
    cancelled: CancellationToken,
    name: String,
    kind: crate::model::ProjectKind,
}

/// Correlates a Device folder selection with its own publisher answer.
///
/// Cancel withdraws the open. One the publisher has not sent is never sent.
/// One on its way is withdrawn by hanging up the connection carrying it: the
/// registry refuses an open whose requester left before it was applied, and
/// the publisher reconnects. If the registry applied the open before it saw
/// the hangup, the project stays open, as any open project does. Closing it
/// again could close a project another window had open.
#[derive(Debug)]
pub struct DeviceProjectPick {
    pub(super) registry: uuid::Uuid,
    cancelled: CancellationToken,
    pub(super) repository: PathBuf,
    /// Ends the connection that carries this open, while it does.
    in_flight: std::sync::Mutex<InFlight>,
}

#[derive(Debug, Default)]
struct InFlight {
    connection: Option<crate::control::Hangup>,
    /// [`DeviceProjectPick::withdraw`] ended the connection, perhaps just
    /// after the daemon answered.
    hung_up: bool,
}

impl DeviceProjectPick {
    pub(super) fn new(registry: uuid::Uuid, repository: PathBuf) -> Self {
        Self {
            registry,
            cancelled: CancellationToken::new(),
            repository,
            in_flight: std::sync::Mutex::default(),
        }
    }

    /// Withdraws the open, wherever it is.
    pub(super) fn withdraw(&self) {
        // Held while cancelling, so the publisher either sees the withdrawal
        // before it sends, or has left the hangup here to take.
        let mut in_flight = self.in_flight.lock().unwrap_or_else(|p| p.into_inner());
        self.cancelled.cancel();
        if let Some(connection) = in_flight.connection.take() {
            connection.hang_up();
            in_flight.hung_up = true;
        }
    }

    pub(super) fn is_withdrawn(&self) -> bool {
        self.cancelled.is_cancelled()
    }

    /// Lets [`Self::withdraw`] end `client` until the daemon answers. False
    /// when the open was withdrawn already and must not be sent.
    fn sending_on(&self, client: &ControlClient) -> bool {
        let mut in_flight = self.in_flight.lock().unwrap_or_else(|p| p.into_inner());
        if self.cancelled.is_cancelled() {
            return false;
        }
        match client.hangup() {
            Ok(connection) => in_flight.connection = Some(connection),
            // Still worth sending: Cancel then stops only the navigation.
            Err(error) => {
                tracing::warn!(%error, "a Device project open cannot be withdrawn once sent")
            }
        }
        true
    }

    /// The daemon answered, or the connection ended: another edit may use it
    /// unless [`Self::hung_up`].
    fn answered(&self) {
        self.in_flight
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .connection
            .take();
    }

    /// Whether Cancel ended the connection that carried this open, even if
    /// the answer arrived first.
    fn hung_up(&self) -> bool {
        self.in_flight
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .hung_up
    }
}

/// Issued after checking the workspace hold for an edit or actor dispatch.
/// A receipt acquires fresh admission before it schedules additional work.
pub(super) struct WorkspaceWriteAdmission(());

pub(super) struct ModelPublisher(async_channel::Sender<ModelRequest>);

impl ModelPublisher {
    fn enqueue(
        &self,
        _admission: &WorkspaceWriteAdmission,
        request: ModelRequest,
    ) -> Result<(), String> {
        self.0.try_send(request).map_err(|error| error.to_string())
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.0.len()
    }
}

pub(super) fn model_channel() -> (ModelPublisher, async_channel::Receiver<ModelRequest>) {
    let (sender, requests) = async_channel::unbounded();
    (ModelPublisher(sender), requests)
}

/// Whether `edit`, first sent at `first`, may still be sent `now`. A clock
/// that moved backwards past the first send proves nothing, so it may not.
fn may_resend(edit: &ModelEdit, first: std::time::SystemTime, now: std::time::SystemTime) -> bool {
    !matches!(edit, ModelEdit::ChangeView { .. })
        || now
            .duration_since(first)
            .is_ok_and(|waited| waited <= REPLAY_LIMIT)
}

/// What the daemon threads hand the window.
#[derive(Debug, Clone)]
pub enum ModelUpdate {
    /// Spawn metadata arrives before the model that first exposes its agent.
    AgentLabels(Vec<(crate::model::AgentId, String)>),
    /// The registry as it stood when the watcher connected.
    ///
    /// This is the only update that means "a connection just began", which is
    /// why it is distinct from [`ModelUpdate::Read`]: it is where the window
    /// compares the registry's identity against the one it recorded and decides
    /// whether anything it holds has ever been shared with this registry.
    ConnectedClosed {
        model: WorkspaceModel,
        closed: Vec<CardId>,
        proof: Option<crate::model::HostSessionProof>,
    },
    /// The authenticated watcher can read the committed model while the
    /// managed successor is still reopening its writer.
    ConnectedReopening {
        model: WorkspaceModel,
        closed: Vec<CardId>,
        proof: crate::model::HostSessionProof,
    },
    /// The publisher waits until the observer establishes this registry before
    /// draining edits. Its reconnect snapshot remains private to its mirror.
    PublisherConnected {
        identity: uuid::Uuid,
        ready: std::sync::mpsc::SyncSender<bool>,
    },
    /// One local write, including canonical rows and only its affected scopes.
    Committed {
        receipt: EditReceipt,
        edit: ModelEdit,
        views: ViewChanges,
    },
    /// A first write did not apply and a fresh read found its pane has left the source.
    MovedPresentationNoop {
        receipt: EditReceipt,
        edit: ModelEdit,
        views: ViewChanges,
    },
    /// Refresh only the scope whose immutable source fields conflicted. A
    /// revision retry cannot make the captured intent authoritative.
    ScopeConflicted {
        identity: Option<uuid::Uuid>,
        scope: crate::workspace_model::views::Scope,
        operation: uuid::Uuid,
        change: crate::workspace_model::views::Change,
        views: ViewChanges,
        error: String,
    },
    RestoreCanonicalTitle,
    /// The daemon answered but has no shared model to give, so this window's
    /// shared panes have no registry to wait for.
    Unavailable(String),
    /// A refresh of the already observed registry from another connection.
    Read(WorkspaceModel),
    ReopenCommitted {
        reopen: Arc<ProjectReopen>,
        receipt: EditReceipt,
        edit: ModelEdit,
        views: ViewChanges,
    },
    ReopenFailed {
        reopen: Arc<ProjectReopen>,
        registry: Option<uuid::Uuid>,
        repository: PathBuf,
        error: String,
    },
    DeviceProjectPicked {
        pick: Arc<DeviceProjectPick>,
        registry: uuid::Uuid,
        result: Result<(), String>,
    },
    /// An edge that changed views, or channel or agent rows beyond what its
    /// edit says, with what it changed: complete views for the scopes it
    /// changed, rather than the whole model.
    Changed {
        sequence: u64,
        edit: ModelEdit,
        changes: EdgeChanges,
    },
    NavigationFailed(String),
    /// The registry answered, or refused, one of this window's project moves.
    /// It arrives after the receipt, or before the model read that restores the
    /// registry's order after a refusal.
    ProjectMoveAnswered {
        refused: bool,
    },
    /// A definitive refusal of the edit itself, rather than an unknown
    /// transport outcome that the publisher will retry.
    RetirementFailed {
        channel: ChannelId,
        error: String,
    },
    /// A definitive refusal of this window's change of a channel's name,
    /// which no receipt will follow, with the registry's reason. The window
    /// counts these changes until each is answered, so the publisher answers
    /// every one it takes exactly once: with this, or with its receipt.
    RetitleRefused {
        channel: ChannelId,
        error: String,
    },
    /// Optional naming yielded after temporary admission pressure. The next
    /// real wake may retry this exact current candidate; this is not a timer.
    TitleDeferred(ModelEdit),
    /// A seed receipt follows the delta path only while this local offer owns
    /// the scope. The attempt is never serialized to the daemon.
    SeedCommitted {
        attempt: uuid::Uuid,
        receipt: EditReceipt,
        edit: ModelEdit,
        views: ViewChanges,
    },
    SeedRefused {
        scope: crate::workspace_model::views::Scope,
        attempt: uuid::Uuid,
        error: String,
    },
    ChannelCreationRefused {
        channel: ChannelId,
        error: String,
    },
    SavedCheckoutRefused {
        channel: ChannelId,
        attempt: uuid::Uuid,
        error: String,
    },
    ViewRefused {
        scope: crate::workspace_model::views::Scope,
        operation: uuid::Uuid,
        error: String,
    },
}

/// What one edge changed, ready to install over the window's model.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct EdgeChanges {
    pub identity: Option<uuid::Uuid>,
    pub views: ViewChanges,
    pub effects: EditEffects,
}

/// Whether `model` is a registry's and holds this project row as a window
/// would open it.
///
/// `OpenProject` is an upsert of the name and kind: against a row the registry
/// holds identically it commits nothing, and its receipt changes nothing
/// either. Every repository load publishes the project it opened, so a window
/// restoring a workspace would otherwise send one such edit per project and
/// reconcile each receipt. A tombstoned or unknown project, a renamed one, or
/// one whose registry has not answered yet still publishes: there the edit (or
/// its refusal) is the news.
fn holds_project(model: &WorkspaceModel, repository: &Path, name: &str, kind: ProjectKind) -> bool {
    model.identity != NO_REGISTRY
        && model
            .project(repository)
            .is_some_and(|held| held.name == name && held.kind == kind)
}

/// Only replace a Git metadata label with a name already learned by a peer.
fn learned_project_name<'a>(project: &SidebarProject, shared: &'a ModelProject) -> Option<&'a str> {
    (project.kind == ProjectKind::Git
        && shared.kind == ProjectKind::Git
        && project.repository == shared.repository
        && project.name != shared.name
        && project.name
            == crate::workspace_model::repository_display_name(&shared.repository, None))
    .then_some(shared.name.as_str())
}

fn automation_agent(agent: &crate::agent_execution::Agent) -> bool {
    matches!(
        agent.origin,
        crate::agent_execution::Origin::Automation { .. }
    )
}

/// A title edge may use the metadata-only projector only when its canonical
/// effects contain no other work. Scoped recovery or lifecycle effects still
/// need the complete reconciliation, even when the original edit was a title.
fn channel_title_only(
    edit: &ModelEdit,
    effects: &EditEffects,
    views: &ViewChanges,
) -> Option<ChannelId> {
    let (ModelEdit::RetitleChannel { id, .. } | ModelEdit::SuggestChannelTitle { id, .. }) = edit
    else {
        return None;
    };
    (effects.views.is_empty()
        && effects.closed.is_empty()
        && effects.projects.is_empty()
        && effects.removed_projects.is_empty()
        && effects.removed_channels.is_empty()
        && effects.navigation_orders.is_empty()
        && effects.project_order.is_none()
        && effects.browser_agents.is_none()
        && effects.agents.is_empty()
        && effects.removed_agents.is_empty()
        && effects.channels.iter().all(|channel| channel.id == *id)
        && views.views.is_empty()
        && views.removed.is_empty()
        && views.absent.is_empty())
    .then_some(*id)
}

/// What installing one edge did.
struct Installed {
    /// Lifecycle work the edge's removals started.
    task: Task<Message>,
    /// Whether the edge changed anything a reconciliation reads.
    changed: bool,
}

/// The edit's kind, such as `ChangeView.Insert`, for traces.
fn edit_kind(edit: &ModelEdit) -> &'static str {
    use crate::workspace_model::views::Change;
    match edit {
        ModelEdit::OpenProject { .. } => "OpenProject",
        ModelEdit::ReopenProject { .. } => "ReopenProject",
        ModelEdit::CloseProject { .. } => "CloseProject",
        ModelEdit::CreateChannel { .. } => "CreateChannel",
        ModelEdit::ResetNavigation { .. } => "ResetNavigation",
        ModelEdit::ReorderNavigation { .. } => "ReorderNavigation",
        ModelEdit::RetitleChannel { .. } => "RetitleChannel",
        ModelEdit::AgentRetitleChannel { .. } => "AgentRetitleChannel",
        ModelEdit::SuggestChannelTitle { .. } => "SuggestChannelTitle",
        ModelEdit::DeleteChannel { .. } => "DeleteChannel",
        ModelEdit::AgentsChanged => "AgentsChanged",
        ModelEdit::SeedView { .. } => "SeedView",
        ModelEdit::ChangeView { change, .. } => match change {
            Change::Insert { .. } => "ChangeView.Insert",
            Change::Update { .. } => "ChangeView.Update",
            Change::Transfer { .. } => "ChangeView.Transfer",
            Change::Remove { .. } => "ChangeView.Remove",
            Change::Move { .. } => "ChangeView.Move",
            Change::InsertIfEmpty { .. } => "ChangeView.InsertIfEmpty",
            Change::RemoveSource { .. } => "ChangeView.RemoveSource",
            Change::UpdateTerminalSource { .. } => "ChangeView.UpdateTerminalSource",
        },
        ModelEdit::SuggestConversationTitle { .. } => "SuggestConversationTitle",
        ModelEdit::RetiredChannelWorkChanged => "RetiredChannelWorkChanged",
        ModelEdit::RetireEmptyChannel { .. } => "RetireEmptyChannel",
        ModelEdit::RetireUnnamedChannel { .. } => "RetireUnnamedChannel",
        ModelEdit::CloseConfirmedProject { .. } => "CloseConfirmedProject",
        ModelEdit::ReorderProjects { .. } => "ReorderProjects",
        ModelEdit::SeedProjectOrder { .. } => "SeedProjectOrder",
    }
}

/// Records an edge's edit and the shape of its change set, so a native trace
/// can count which kinds of edge a workload pays for.
fn trace_edge(update: &ModelUpdate) {
    if !tracing::enabled!(target: "cagents::workspace_pipeline", tracing::Level::DEBUG) {
        return;
    }
    let (source, edit, effects, views) = match update {
        ModelUpdate::Committed {
            receipt,
            edit,
            views,
        } => ("receipt", edit, &receipt.effects, views),
        ModelUpdate::Changed { edit, changes, .. } => {
            ("observer", edit, &changes.effects, &changes.views)
        }
        _ => return,
    };
    tracing::debug!(target: "cagents::workspace_pipeline", stage = "edge", source,
        kind = edit_kind(edit),
        effect_views = effects.views.len(), closed = effects.closed.len(),
        channels = effects.channels.len(), projects = effects.projects.len(),
        removed_projects = effects.removed_projects.len(),
        removed_channels = effects.removed_channels.len(),
        navigation = effects.navigation_orders.len(), agents = effects.agents.len(),
        removed_agents = effects.removed_agents.len(), views = views.views.len(),
        removed_views = views.removed.len(), absent_views = views.absent.len(),
        "Received a shared model edge");
}

/// Metadata rows have independent clocks: a newer receipt for one scope must
/// not discard a delayed observer edge for a different channel or project.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) enum MetadataKey {
    Project(PathBuf),
    Channel(ChannelId),
    Navigation(PathBuf),
    Agent(crate::model::AgentId),
    /// The one shared order of projects.
    ProjectOrder,
    /// The one list of agent browser panes and who controls each.
    BrowserAgents,
}

/// What a run of shared model updates owes the window at its end, or before
/// an update that must meet the window reconciled.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct ObservedRun {
    /// The complete reconciliation its edges deferred.
    reconcile: bool,
    /// A notification activation that agent labels made worth retrying,
    /// once the window is reconciled.
    activation: bool,
}

/// Whether `update` may leave the reconciliation it ends with to the end of
/// its run: canonical edges and the labels that precede them, which read
/// nothing a reconciliation produces before their own.
fn defers_reconciliation(update: &ModelUpdate) -> bool {
    matches!(
        update,
        ModelUpdate::Changed { .. }
            | ModelUpdate::Committed { .. }
            | ModelUpdate::SeedCommitted { .. }
            | ModelUpdate::AgentLabels(_)
    )
}

#[cfg(test)]
thread_local! {
    static COMPLETE_RECONCILIATIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// How many complete reconciliations against a registry this thread has run.
#[cfg(test)]
pub(super) fn complete_reconciliations() -> usize {
    COMPLETE_RECONCILIATIONS.with(std::cell::Cell::get)
}

/// What settling a run started, kept as no task when it started none.
fn settled_tasks(tasks: Vec<Task<Message>>) -> Task<Message> {
    if tasks.is_empty() {
        Task::none()
    } else {
        Task::batch(tasks)
    }
}

const WIRE_BACKLOG: usize = 128;
const IDLE_CHECK: Duration = Duration::from_secs(5);

/// Switch to dedicated sockets if a baseline or live edge needs longer than
/// this to resolve. The dedicated sockets use their ordinary deadlines.
const SHARED_OBSERVATION_BUDGET: Duration = Duration::from_secs(1);

/// Names the thread that observes terminal inventory on its own connection
/// after the shared transport splits.
const INVENTORY_OBSERVER_THREAD: &str = "cagents-terminal-inventory";

/// Watches the daemon's model and terminal inventory on the same connection.
pub(super) fn observe_workspace_model(
    endpoint: crate::device::DeviceEndpoint,
    model: async_channel::Sender<ModelUpdate>,
    inventory: Option<async_channel::Sender<InventoryObservation>>,
) {
    let observer = std::thread::Builder::new()
        .name("cagents-window-observer".into())
        .spawn(move || {
            run_window_observers(
                &model,
                inventory.as_ref(),
                &|| connect_observer(endpoint),
                Reconnect::PRIMARY,
                SHARED_OBSERVATION_BUDGET,
            );
        });
    if let Err(error) = observer {
        tracing::warn!(%error, "could not start observing the shared workspace and terminal inventory");
    }
}

/// Watches another device's model, until `model`'s receivers are gone.
///
/// Watching never starts that device's daemon, and the window's terminal
/// inventory stays its primary's alone.
pub(super) fn observe_device_model(
    endpoint: crate::device::DeviceEndpoint,
    model: async_channel::Sender<ModelUpdate>,
) {
    let observer = std::thread::Builder::new()
        .name("cagents-device-observer".into())
        .spawn(move || run_device_observer(&model, &|| connect_existing(endpoint)));
    if let Err(error) = observer {
        tracing::warn!(%error, ?endpoint, "could not start observing another device's workspace");
    }
}

fn run_device_observer(
    model: &async_channel::Sender<ModelUpdate>,
    connect: &impl Fn() -> Result<ControlClient, ControlError>,
) {
    run_observer(Some(model), None, connect, Reconnect::DEVICE, None, None);
}

/// Connects to `endpoint`'s daemon only if it is already running.
fn connect_existing(
    endpoint: crate::device::DeviceEndpoint,
) -> Result<ControlClient, ControlError> {
    let socket = endpoint
        .existing_socket_path()
        .map_err(ControlError::Connect)?;
    ControlClient::connect(&socket)
}

pub(super) fn connect_observer(
    endpoint: crate::device::DeviceEndpoint,
) -> Result<ControlClient, ControlError> {
    // Never start a daemon just to watch it. The window can publish edits or
    // start a terminal when it actually has work.
    let socket = endpoint.socket_path().map_err(ControlError::Connect)?;
    ControlClient::connect(&socket)
}

fn observers_closed(
    model: Option<&async_channel::Sender<ModelUpdate>>,
    inventory: Option<&async_channel::Sender<InventoryObservation>>,
) -> bool {
    model.is_none_or(async_channel::Sender::is_closed)
        && inventory.is_none_or(async_channel::Sender::is_closed)
}

/// Waits `delay`, or less once nobody is left to tell: a device's observer
/// can wait a minute, and one the window stopped showing should end soon.
fn sleep_unless_closed(
    delay: Duration,
    model: Option<&async_channel::Sender<ModelUpdate>>,
    inventory: Option<&async_channel::Sender<InventoryObservation>>,
) {
    const SLICE: Duration = Duration::from_secs(1);
    let until = Instant::now() + delay;
    loop {
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() || observers_closed(model, inventory) {
            return;
        }
        std::thread::sleep(left.min(SLICE));
    }
}

fn run_window_observers(
    model: &async_channel::Sender<ModelUpdate>,
    inventory: Option<&async_channel::Sender<InventoryObservation>>,
    connect: &(impl Fn() -> Result<ControlClient, ControlError> + Sync),
    reconnect: Reconnect,
    shared_budget: Duration,
) {
    let exit = run_observer(
        Some(model),
        inventory,
        connect,
        reconnect,
        inventory.map(|_| shared_budget),
        None,
    );
    let (Some(inventory), ObserverExit::Split(pending_workspace)) = (inventory, exit) else {
        return;
    };
    // The shared stream is already dropped. A bad response from one topic,
    // including a partial frame, must never make the other repeatedly fail
    // to start. Use independent transports for the rest of this window.
    std::thread::scope(|scope| {
        if let Err(error) = std::thread::Builder::new()
            .name(INVENTORY_OBSERVER_THREAD.into())
            .spawn_scoped(scope, || {
                run_observer(None, Some(inventory), connect, reconnect, None, None);
            })
        {
            tracing::warn!(%error, "could not start a dedicated terminal inventory observer");
        }
        run_observer(
            Some(model),
            None,
            connect,
            reconnect,
            None,
            pending_workspace,
        );
    });
}

struct WorkspaceCarry {
    proof: crate::model::HostSessionProof,
    watch: WorkspaceObservation,
    edges: VecDeque<ModelEdge>,
    watch_failed_with_edges: bool,
}

impl WorkspaceCarry {
    fn from_watch(
        client: &ControlClient,
        watch: WorkspaceObservation,
        first: Option<ModelEdge>,
    ) -> Box<Self> {
        Box::new(Self {
            proof: client.proof().clone(),
            watch,
            edges: first.into_iter().collect(),
            watch_failed_with_edges: false,
        })
    }

    fn prepare_before_watch(
        &mut self,
        client: &mut ControlClient,
        sender: &async_channel::Sender<ModelUpdate>,
        deadline: Option<Instant>,
    ) -> Result<bool, ControlError> {
        let unlabelled = self
            .edges
            .iter()
            .map(|edge| edge.effects.agents.as_slice())
            .find(|agents| self.watch.needs_agent_labels(agents));
        if let Some(agents) = unlabelled
            && !self
                .watch
                .read_new_agent_labels(client, sender, agents, deadline)?
        {
            return Ok(false);
        }

        if self.watch_failed_with_edges {
            // A failed subscription already contributed one extra backlog.
            // Retry without subscribing until that bounded carry is replayed.
            let (snapshot, _) = client.read_workspace_state_before(deadline)?;
            if snapshot.identity != self.watch.identity {
                return Ok(false);
            }
            self.replay(&snapshot, sender)?;
            self.watch.mirror = Mirror::for_model(&snapshot);
            self.watch_failed_with_edges = false;
        }
        Ok(!sender.is_closed())
    }

    fn replay(
        &mut self,
        snapshot: &WorkspaceModel,
        sender: &async_channel::Sender<ModelUpdate>,
    ) -> Result<(), ControlError> {
        if snapshot.identity != self.watch.identity {
            self.edges.clear();
            return Ok(());
        }
        if self.edges.is_empty() {
            return Ok(());
        }
        if self
            .edges
            .iter()
            .any(|edge| edge.sequence > snapshot.sequence)
        {
            return Err(ControlError::UnexpectedResponse {
                expected: "a workspace snapshot covering buffered changes",
                actual: "an older workspace snapshot",
            });
        }
        let views: HashMap<_, _> = snapshot
            .views
            .iter()
            .map(|view| (&view.scope, view))
            .collect();
        while let Some(edge) = self.edges.pop_front() {
            let changes = self
                .watch
                .resolve_views(&edge, |scope| {
                    Ok::<_, std::convert::Infallible>((
                        views.get(scope).copied().cloned(),
                        snapshot.sequence,
                    ))
                })
                .unwrap_or_else(|error| match error {});
            if !self.watch.send_edge(sender, edge, changes) {
                break;
            }
        }
        Ok(())
    }
}

enum ObserverExit {
    Closed,
    Split(Option<Box<WorkspaceCarry>>),
}

enum ObserveFailure {
    Connection(ControlError),
    Request {
        error: ControlError,
        pending_workspace: Option<Box<WorkspaceCarry>>,
    },
}

/// Clean termination can use the same connection plan for the next daemon.
fn daemon_connection_ended(error: &ControlError) -> bool {
    use crate::terminal_ipc::FrameError;
    use std::io::ErrorKind;

    match error {
        ControlError::ConnectionClosed
        | ControlError::UnexpectedMessage {
            expected: "a correlated response",
            actual: "host_shutting_down",
        } => true,
        ControlError::Frame(FrameError::Io(error)) => matches!(
            error.kind(),
            ErrorKind::BrokenPipe
                | ErrorKind::ConnectionReset
                | ErrorKind::ConnectionAborted
                | ErrorKind::NotConnected
        ),
        _ => false,
    }
}

fn run_observer(
    model: Option<&async_channel::Sender<ModelUpdate>>,
    inventory: Option<&async_channel::Sender<InventoryObservation>>,
    connect: &impl Fn() -> Result<ControlClient, ControlError>,
    reconnect: Reconnect,
    shared_budget: Option<Duration>,
    mut pending_workspace: Option<Box<WorkspaceCarry>>,
) -> ObserverExit {
    // Attempts in a row that found no daemon to answer.
    let mut failures: u32 = 0;
    while !observers_closed(model, inventory) {
        let result = match connect() {
            Ok(mut client) => {
                failures = 0;
                observe_with_client(
                    model,
                    inventory,
                    &mut client,
                    reconnect.first,
                    shared_budget,
                    pending_workspace.take(),
                )
            }
            Err(error) => {
                failures = failures.saturating_add(1);
                Err(ObserveFailure::Connection(error))
            }
        };
        match result {
            Ok(()) => break,
            Err(ObserveFailure::Request {
                error,
                pending_workspace: carried,
            }) => {
                if shared_budget.is_some() && !daemon_connection_ended(&error) {
                    tracing::debug!(%error, "observing workspace and terminal inventory separately");
                    return ObserverExit::Split(carried);
                }
                pending_workspace = carried;
                tracing::debug!(%error, "daemon window observation ended");
            }
            Err(ObserveFailure::Connection(error)) => {
                tracing::debug!(%error, "daemon window observation ended");
            }
        }
        sleep_unless_closed(reconnect.after(failures.max(1)), model, inventory);
    }
    ObserverExit::Closed
}

fn observe_with_client(
    model: Option<&async_channel::Sender<ModelUpdate>>,
    inventory: Option<&async_channel::Sender<InventoryObservation>>,
    client: &mut ControlClient,
    retry_delay: Duration,
    shared_budget: Option<Duration>,
    mut pending_workspace: Option<Box<WorkspaceCarry>>,
) -> Result<(), ObserveFailure> {
    pending_workspace = pending_workspace.filter(|pending| {
        model.is_some_and(|sender| !sender.is_closed()) && client.proof() == &pending.proof
    });
    if let (Some(sender), Some(pending)) = (model, pending_workspace.as_mut()) {
        let deadline = shared_budget.map(|budget| Instant::now() + budget);
        match pending.prepare_before_watch(client, sender, deadline) {
            Ok(true) => {}
            Ok(false) => pending_workspace = None,
            Err(error) => {
                return Err(ObserveFailure::Request {
                    error,
                    pending_workspace,
                });
            }
        }
    }
    // Even an empty, proved carry supplies the basis for new edges decoded
    // if the next Watch fails before supplying its own snapshot.
    let mut inventory_retry = inventory.map(|_| Instant::now());
    let mut model_retry = model.map(|_| Instant::now());
    let mut workspace = None;
    while !observers_closed(model, inventory) {
        let now = Instant::now();
        // Establish the workspace before starting the potentially paged
        // inventory. The window's initial layout can settle while it lists.
        if let Some(sender) = model.filter(|sender| !sender.is_closed())
            && model_retry.is_some_and(|retry| now >= retry)
        {
            let deadline = shared_budget.map(|budget| Instant::now() + budget);
            workspace =
                WorkspaceObservation::start(client, sender, deadline, &mut pending_workspace)
                    .map_err(|error| {
                        if let Some(pending) = &mut pending_workspace {
                            let edges = client.take_window_workspace_edges();
                            pending.watch_failed_with_edges =
                                !pending.edges.is_empty() && !edges.is_empty();
                            pending.edges.extend(edges);
                        }
                        observation_request_failure(
                            client,
                            inventory.filter(|_| inventory_retry.is_none()),
                            pending_workspace.take(),
                            error,
                        )
                    })?;
            model_retry = workspace.is_none().then(|| Instant::now() + retry_delay);
        }
        if let Some(sender) = inventory.filter(|sender| !sender.is_closed())
            && inventory_retry.is_some_and(|retry| now >= retry)
        {
            let inventory_ready = match watch_inventory(client, sender, shared_budget) {
                Ok(ready) => ready,
                Err(error) => {
                    let pending = workspace.and_then(|watch| watch.carry(client, None));
                    return Err(observation_request_failure(client, None, pending, error));
                }
            };
            inventory_retry = (!inventory_ready).then(|| Instant::now() + retry_delay);
        }

        let until = [
            inventory
                .filter(|sender| !sender.is_closed())
                .and(inventory_retry),
            model.filter(|sender| !sender.is_closed()).and(model_retry),
        ]
        .into_iter()
        .flatten()
        .fold(Instant::now() + IDLE_CHECK, Instant::min);

        let observation = match client.next_window_observation(until) {
            Ok(observation) => observation,
            Err(error) if daemon_connection_ended(&error) => {
                return Err(ObserveFailure::Connection(error));
            }
            Err(error) => {
                let pending = workspace.and_then(|watch| watch.carry(client, None));
                return Err(observation_request_failure(
                    client,
                    inventory.filter(|_| inventory_retry.is_none()),
                    pending,
                    error,
                ));
            }
        };
        match observation {
            Some(WindowObservation::TerminalCreated(terminal)) if inventory_retry.is_none() => {
                if let Some(sender) = inventory {
                    let _ = sender.try_send(InventoryObservation::Created(vec![*terminal]));
                }
            }
            Some(WindowObservation::WorkspaceChanged(edge)) => {
                if matches!(workspace.as_ref(), Some(WorkspaceWatch::Reopening)) {
                    // Recovery closes this subscription once the writable
                    // model is installed. An edge here has no writable
                    // baseline and must never enter the resubscribe carry.
                    return Err(observation_request_failure(
                        client,
                        inventory.filter(|_| inventory_retry.is_none()),
                        None,
                        ControlError::UnexpectedMessage {
                            expected: "read-only workspace observation to end",
                            actual: "workspace_model_edited",
                        },
                    ));
                }
                if let (Some(sender), Some(WorkspaceWatch::Writable(watch))) =
                    (model, workspace.as_mut())
                {
                    let deadline = shared_budget.map(|budget| Instant::now() + budget);
                    match watch.resolve(client, sender, &edge, deadline) {
                        Ok(Some(views)) => {
                            if watch.send_edge(sender, *edge, views) {
                                continue;
                            }
                        }
                        Ok(None) => {}
                        Err(error) => {
                            let pending = workspace
                                .take()
                                .and_then(|watch| watch.carry(client, Some(*edge)));
                            return Err(observation_request_failure(
                                client,
                                inventory.filter(|_| inventory_retry.is_none()),
                                pending,
                                error,
                            ));
                        }
                    }
                    workspace = None;
                    model_retry = Some(Instant::now() + retry_delay);
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn observation_request_failure(
    client: &mut ControlClient,
    live_inventory: Option<&async_channel::Sender<InventoryObservation>>,
    mut pending_workspace: Option<Box<WorkspaceCarry>>,
    error: ControlError,
) -> ObserveFailure {
    if let Some(sender) = live_inventory {
        // This watch already published its snapshot, so complete creation
        // edges can still be delivered in order from the pinned connection.
        for terminal in client.take_window_terminal_creations() {
            let _ = sender.try_send(InventoryObservation::Created(vec![terminal]));
        }
    }
    if let Some(pending) = &mut pending_workspace {
        pending.edges.extend(client.take_window_workspace_edges());
    }
    ObserveFailure::Request {
        error,
        pending_workspace: pending_workspace.filter(|pending| !pending.edges.is_empty()),
    }
}

fn watch_inventory(
    client: &mut ControlClient,
    sender: &async_channel::Sender<InventoryObservation>,
    budget: Option<Duration>,
) -> Result<bool, ControlError> {
    // A creation during the list is buffered, then follows the snapshot.
    // A correlated refusal ends only this watch.
    let deadline = budget.map(|budget| Instant::now() + budget);
    client.prepare_window_watch(WindowWatch::Inventory, WIRE_BACKLOG);
    match client
        .watch_terminals_before(deadline)
        .and_then(|()| match deadline {
            Some(deadline) => client.list_for_window_watch(deadline),
            None => client.list(),
        }) {
        Ok(listed) => Ok(sender
            .try_send(InventoryObservation::Snapshot(listed))
            .is_ok()),
        Err(error @ ControlError::Remote { .. }) => {
            tracing::debug!(%error, "daemon terminal inventory watch refused");
            Ok(false)
        }
        Err(error) => Err(error),
    }
}

enum WorkspaceWatch {
    Writable(WorkspaceObservation),
    Reopening,
}

impl WorkspaceWatch {
    fn carry(
        self,
        client: &ControlClient,
        first: Option<ModelEdge>,
    ) -> Option<Box<WorkspaceCarry>> {
        match self {
            Self::Writable(watch) => Some(WorkspaceCarry::from_watch(client, watch, first)),
            Self::Reopening => None,
        }
    }
}

struct WorkspaceObservation {
    mirror: Mirror,
    identity: uuid::Uuid,
    labelled: HashSet<crate::model::AgentId>,
}

impl WorkspaceObservation {
    fn start(
        client: &mut ControlClient,
        sender: &async_channel::Sender<ModelUpdate>,
        deadline: Option<Instant>,
        pending_workspace: &mut Option<Box<WorkspaceCarry>>,
    ) -> Result<Option<WorkspaceWatch>, ControlError> {
        // The daemon subscribes and reads in one request, leaving no gap
        // between the snapshot and later edits.
        client.prepare_window_watch(WindowWatch::Workspace, WIRE_BACKLOG);
        let crate::control::WorkspaceObservation {
            model,
            closed,
            reopening_labels,
        } = match client.watch_workspace_with_reopening_before(deadline) {
            Ok(state) => state,
            Err(error) => {
                if let ControlError::Remote { message, .. } = &error {
                    if message == crate::workspace_model::REGISTRY_UNAVAILABLE {
                        let _ = sender.try_send(ModelUpdate::Unavailable(message.clone()));
                    }
                    tracing::debug!(%message, "daemon workspace watch refused");
                    if pending_workspace.is_none() {
                        return Ok(None);
                    }
                }
                return Err(error);
            }
        };
        if let Some(labels) = reopening_labels {
            *pending_workspace = None;
            // Labels trigger reconciliation. Install the writer hold before
            // publishing them, even when this connection also watches PTYs.
            if sender
                .try_send(ModelUpdate::ConnectedReopening {
                    model,
                    closed,
                    proof: client.proof().clone(),
                })
                .is_err()
                || (!labels.is_empty()
                    && sender.try_send(ModelUpdate::AgentLabels(labels)).is_err())
            {
                return Ok(None);
            }
            return Ok(Some(WorkspaceWatch::Reopening));
        }
        // The watch is already registered. Replay old actions from this
        // snapshot before publishing it, without issuing per-scope reads.
        if let Some(pending) = pending_workspace.as_mut() {
            pending.replay(&model, sender)?;
        }
        let replayed = pending_workspace
            .take()
            .filter(|pending| pending.watch.identity == model.identity);
        let continuing = replayed.is_some();
        let mut watch = Self {
            mirror: Mirror::for_model(&model),
            identity: model.identity,
            labelled: replayed
                .map(|pending| pending.watch.labelled)
                .unwrap_or_default(),
        };
        let inventory = model
            .agents
            .iter()
            .map(|agent| agent.id)
            .collect::<HashSet<_>>();
        watch.labelled.retain(|id| inventory.contains(id));
        match watch.read_new_agent_labels(client, sender, &model.agents, deadline) {
            Ok(true) => {}
            Ok(false) => return Ok(None),
            Err(error) => {
                if continuing {
                    // Old actions are already delivered. Only this watch's
                    // new, bounded backlog can carry past a label failure.
                    *pending_workspace = Some(WorkspaceCarry::from_watch(client, watch, None));
                }
                return Err(error);
            }
        }
        if sender
            .try_send(ModelUpdate::ConnectedClosed {
                model,
                closed,
                proof: Some(client.proof().clone()),
            })
            .is_err()
        {
            return Ok(None);
        }
        Ok(Some(WorkspaceWatch::Writable(watch)))
    }

    fn resolve(
        &mut self,
        client: &mut ControlClient,
        sender: &async_channel::Sender<ModelUpdate>,
        edge: &ModelEdge,
        deadline: Option<Instant>,
    ) -> Result<Option<ViewChanges>, ControlError> {
        if sender.is_closed()
            || !self.read_new_agent_labels(client, sender, &edge.effects.agents, deadline)?
        {
            return Ok(None);
        }
        self.resolve_views(edge, |scope| {
            client.read_workspace_view_before(scope.clone(), deadline)
        })
        .map(Some)
    }

    fn resolve_views<E>(
        &mut self,
        edge: &ModelEdge,
        mut read: impl FnMut(
            &crate::workspace_model::views::Scope,
        ) -> Result<(Option<crate::workspace_model::views::View>, u64), E>,
    ) -> Result<ViewChanges, E> {
        let applied = self.mirror.apply(&edge.edit, &edge.effects);
        let mut views = applied.changes;
        views.sequence = edge.sequence;

        // An unresolved apply only removes retired scopes. Those removals
        // replay unchanged. Stage every read before installing any, so a
        // failed edge can still reproduce the reads and their watermarks.
        let reads = applied
            .unresolved
            .into_iter()
            .map(|scope| read(&scope).map(|(view, read_sequence)| (scope, view, read_sequence)))
            .collect::<Result<Vec<_>, _>>()?;
        for (scope, view, read_sequence) in reads {
            let installed = self.mirror.install_at(scope, view, read_sequence);
            views.observed.extend(installed.observed);
            views.views.extend(installed.views);
            views.removed.extend(installed.removed);
            views.absent.extend(installed.absent);
        }
        Ok(views)
    }

    fn send_edge(
        &mut self,
        sender: &async_channel::Sender<ModelUpdate>,
        edge: ModelEdge,
        views: ViewChanges,
    ) -> bool {
        for id in &edge.effects.removed_agents {
            self.labelled.remove(id);
        }
        sender
            .try_send(ModelUpdate::Changed {
                sequence: edge.sequence,
                edit: edge.edit,
                changes: EdgeChanges {
                    identity: Some(self.identity),
                    views,
                    effects: edge.effects,
                },
            })
            .is_ok()
    }

    fn needs_agent_labels(&self, agents: &[crate::agent_execution::Agent]) -> bool {
        agents
            .iter()
            .any(|agent| !self.labelled.contains(&agent.id))
    }

    /// Labels are immutable acceptance metadata. Read them once per new
    /// inventory, without loading a hidden transcript or polling it.
    fn read_new_agent_labels(
        &mut self,
        client: &mut ControlClient,
        sender: &async_channel::Sender<ModelUpdate>,
        agents: &[crate::agent_execution::Agent],
        deadline: Option<Instant>,
    ) -> Result<bool, ControlError> {
        if !self.needs_agent_labels(agents) {
            return Ok(true);
        }
        let (identity, labels) = client.read_agent_labels_before(deadline)?;
        if identity != self.identity {
            tracing::debug!("the workspace registry changed while reading agent labels");
            return Ok(false);
        }
        self.labelled.extend(labels.iter().map(|(id, _)| *id));
        Ok(sender.try_send(ModelUpdate::AgentLabels(labels)).is_ok())
    }
}

/// Publishes this window's shared-model mutations.
pub(super) fn publish_workspace_model(
    endpoint: crate::device::DeviceEndpoint,
    updates: async_channel::Sender<ModelUpdate>,
    requests: async_channel::Receiver<ModelRequest>,
) {
    let publisher = std::thread::Builder::new()
        .name("cagents-workspace-model-publisher".into())
        .spawn(move || {
            let mut pending = None;
            while !requests.is_closed() || pending.is_some() {
                match publish(endpoint, &updates, &requests, &mut pending) {
                    // Cancel ended the connection, not the daemon: reconnect
                    // at once for the edits behind it.
                    Ok(()) => {}
                    Err(error) => {
                        tracing::debug!(%error, "shared workspace model publishing ended");
                        std::thread::sleep(RECONNECT_DELAY);
                    }
                }
            }
        });
    if let Err(error) = publisher {
        tracing::warn!(
            %error,
            "could not start the shared workspace model publisher; channels created in this \
             window will not reach any other"
        );
    }
}

fn publish(
    endpoint: crate::device::DeviceEndpoint,
    updates: &async_channel::Sender<ModelUpdate>,
    requests: &async_channel::Receiver<ModelRequest>,
    pending: &mut Option<Unsent>,
) -> Result<(), String> {
    // Unlike the observer, the publisher starts a daemon: a channel the user
    // just created has to reach the registry, and there is no registry without
    // a daemon to hold it.
    let mut client = crate::terminal::connect_ready_daemon_at(
        endpoint,
        crate::notifications::Application::Cagents,
    )
    .map_err(|error| error.to_string())?
    .client;
    // This connection may reach a replaced registry. Its one baseline is a
    // reconnect read; subsequent edits and conflicts read affected scopes only.
    let (model, _) = client
        .read_workspace_state()
        .map_err(|error| error.to_string())?;
    let mut mirror = Mirror::for_model(&model);
    let (ready, waiting) = std::sync::mpsc::sync_channel(1);
    updates
        .send_blocking(ModelUpdate::PublisherConnected {
            identity: model.identity,
            ready,
        })
        .map_err(|error| error.to_string())?;
    // The observer owns registry identity. Until the UI has received its
    // baseline, keep every queued edit and any uncertain prior write pending.
    // Only this worker waits; the UI and daemon hold no lock for the handshake.
    loop {
        match waiting.recv_timeout(Duration::from_millis(100)) {
            Ok(true) => break,
            Ok(false) => {
                return Err("the publisher is waiting for the observer's registry baseline".into());
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                return Err("the window stopped publishing".into());
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) if updates.is_closed() => {
                return Err("the window stopped publishing".into());
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
        }
    }
    publish_with_mirror(updates, requests, pending, &mut client, &mut mirror)
}

#[cfg(test)]
fn publish_with_client(
    updates: &async_channel::Sender<ModelUpdate>,
    requests: &async_channel::Receiver<ModelRequest>,
    pending: &mut Option<Unsent>,
    client: &mut ControlClient,
) -> Result<(), String> {
    publish_with_mirror(updates, requests, pending, client, &mut Mirror::default())
}

/// Sends edits until the connection fails, or ends it to withdraw a Device
/// project open, which returns `Ok`.
fn publish_with_mirror(
    updates: &async_channel::Sender<ModelUpdate>,
    requests: &async_channel::Receiver<ModelRequest>,
    pending: &mut Option<Unsent>,
    client: &mut ControlClient,
    mirror: &mut Mirror,
) -> Result<(), String> {
    loop {
        let (request, first) = match pending.take() {
            Some(unsent) => unsent,
            None => {
                let request = requests
                    .recv_blocking()
                    .map_err(|_| "the window stopped publishing".to_owned())?;
                let first = request
                    .close_committed_at
                    .unwrap_or_else(std::time::SystemTime::now);
                (request, first)
            }
        };
        if !may_resend(&request.edit, first, std::time::SystemTime::now()) {
            tracing::warn!("a pane change waited too long for the daemon and was not resent");
            if let ModelEdit::ChangeView {
                scope,
                operation,
                change,
                ..
            } = &request.edit
            {
                let reason = if matches!(
                    change,
                    crate::workspace_model::views::Change::Transfer { .. }
                ) {
                    "The pane move timed out while waiting for cagents. Check where the pane is before trying again."
                } else {
                    "The pane change waited too long for the daemon to be resent"
                };
                let _ = updates.send_blocking(ModelUpdate::ViewRefused {
                    scope: scope.clone(),
                    operation: *operation,
                    error: reason.into(),
                });
            }
            continue;
        }
        if let ModelEdit::ChangeView {
            scope, operation, ..
        } = &request.edit
            && let Some((registry, _)) = &request.placement_close
            && mirror.identity() != Some(*registry)
        {
            let _ = updates.send_blocking(ModelUpdate::ViewRefused {
                scope: scope.clone(),
                operation: *operation,
                error: "The workspace registry changed before the pane could be removed".into(),
            });
            continue;
        }
        if request
            .reopen
            .as_ref()
            .is_some_and(|reopen| reopen.cancelled.is_cancelled())
            || request
                .device_project_pick
                .as_ref()
                .is_some_and(|pick| pick.is_withdrawn())
        {
            continue;
        }
        let project_registry = request
            .reopen
            .as_ref()
            .map(|reopen| reopen.observed_close.registry)
            .or_else(|| {
                request
                    .device_project_pick
                    .as_ref()
                    .map(|pick| pick.registry)
            });
        if project_registry
            .is_some_and(|registry| registry != NO_REGISTRY && mirror.identity() != Some(registry))
        {
            // The publisher must reconnect if the window already saw a new registry.
            let reason = if request.reopen.is_some() {
                "the publisher's connection predates this project reopen"
            } else {
                "the publisher's connection does not match this project selection"
            };
            *pending = Some((request, first));
            return Err(reason.into());
        }
        #[cfg(feature = "development")]
        if let Some(update) = terminal_creation_fixture::update(&request, client)? {
            updates
                .send_blocking(update)
                .map_err(|error| error.to_string())?;
            continue;
        }
        // Retained until it is sent, so a daemon replaced mid-publish costs a
        // reconnection rather than the edit.
        *pending = Some((
            ModelRequest {
                may_have_been_sent: true,
                ..request.clone()
            },
            first,
        ));
        let publication = request;
        let seed_attempt = publication.seed_attempt;
        let saved_checkout_attempt = publication.saved_checkout_attempt;
        let reopen = publication.reopen.clone();
        let request = &publication.edit;
        let pick = publication.device_project_pick.as_deref();
        if pick.is_some_and(|pick| !pick.sending_on(client)) {
            *pending = None;
            continue;
        }
        match send_with_mirror(client, &publication, updates, mirror) {
            Ok(()) => {
                *pending = None;
                if matches!(&request, ModelEdit::ReorderProjects { .. }) {
                    let _ =
                        updates.send_blocking(ModelUpdate::ProjectMoveAnswered { refused: false });
                }
                if publication
                    .device_project_pick
                    .as_ref()
                    .is_some_and(|pick| pick.hung_up())
                {
                    // Cancel arrived with the answer and ended a connection
                    // the next edit would otherwise fail on.
                    return Ok(());
                }
            }
            Err(error) => {
                // A refusal is final: the registry rejected the edit itself, so
                // resending it to a fresh connection would be refused
                // identically and retrying would never stop.
                if matches!(
                    &error,
                    ControlError::Remote {
                        retryable: false,
                        ..
                    }
                ) {
                    *pending = None;
                    if matches!(
                        &request,
                        ModelEdit::ReorderNavigation { .. }
                            | ModelEdit::ResetNavigation { .. }
                            | ModelEdit::ReorderProjects { .. }
                    ) {
                        let _ =
                            updates.send_blocking(ModelUpdate::NavigationFailed(error.to_string()));
                    }
                    if matches!(&request, ModelEdit::ReorderProjects { .. }) {
                        // The window moved the project before asking, and no
                        // receipt will settle it: show the registry's order.
                        let _ = updates
                            .send_blocking(ModelUpdate::ProjectMoveAnswered { refused: true });
                        let model = client
                            .read_workspace_model()
                            .map_err(|error| error.to_string())?;
                        let _ = updates.send_blocking(ModelUpdate::Read(model));
                    }
                    if matches!(&request, ModelEdit::SuggestConversationTitle { .. }) {
                        // A refused suggestion is not replayed against a newer
                        // owner. Restore the authoritative name after optimism.
                        let _ = updates.send_blocking(ModelUpdate::RestoreCanonicalTitle);
                    }
                    if let ModelEdit::ChangeView {
                        scope,
                        operation,
                        change,
                        ..
                    } = &request
                    {
                        if matches!(
                            change,
                            crate::workspace_model::views::Change::Remove { .. }
                                | crate::workspace_model::views::Change::RemoveSource { .. }
                                | crate::workspace_model::views::Change::UpdateTerminalSource { .. }
                        ) {
                            match client.read_workspace_view(scope.clone()) {
                                Ok((view, sequence)) => {
                                    let views = mirror.install_at(scope.clone(), view, sequence);
                                    let _ = updates.send_blocking(ModelUpdate::ScopeConflicted {
                                        identity: mirror.identity(),
                                        scope: scope.clone(),
                                        operation: *operation,
                                        change: change.clone(),
                                        views,
                                        error: error.to_string(),
                                    });
                                }
                                Err(read_error) => {
                                    // The refusal is definitive even if the
                                    // connection dropped before the follow-up read.
                                    let _ = updates.send_blocking(ModelUpdate::ViewRefused {
                                        scope: scope.clone(),
                                        operation: *operation,
                                        error: error.to_string(),
                                    });
                                    return Err(read_error.to_string());
                                }
                            }
                        } else {
                            tracing::debug!(%error, "the registry refused a view edit");
                            // The registry's own sentence, which a refused
                            // new terminal shows in its pane.
                            let reason = match &error {
                                ControlError::Remote { message, .. } => message.clone(),
                                other => other.to_string(),
                            };
                            let _ = updates.send_blocking(ModelUpdate::ViewRefused {
                                scope: scope.clone(),
                                operation: *operation,
                                error: reason,
                            });
                        }
                    }
                    if let (
                        ModelEdit::SeedView { scope, .. },
                        ControlError::Remote { message, .. },
                    ) = (&request, &error)
                    {
                        let _ = updates.send_blocking(ModelUpdate::SeedRefused {
                            scope: scope.clone(),
                            attempt: seed_attempt.expect("a seed publication has an attempt"),
                            error: message.clone(),
                        });
                    }
                    if let ModelEdit::CreateChannel { id, .. } = &request {
                        let update = match saved_checkout_attempt {
                            Some(attempt) => ModelUpdate::SavedCheckoutRefused {
                                channel: *id,
                                attempt,
                                error: error.to_string(),
                            },
                            None => ModelUpdate::ChannelCreationRefused {
                                channel: *id,
                                error: error.to_string(),
                            },
                        };
                        let _ = updates.send_blocking(update);
                    }
                    if let (
                        ModelEdit::RetitleChannel { id, .. },
                        ControlError::Remote { message, .. },
                    ) = (&request, &error)
                    {
                        // The window counts the channel as named until its
                        // rename is answered, and this is the only answer.
                        let _ = updates.send_blocking(ModelUpdate::RetitleRefused {
                            channel: *id,
                            error: message.clone(),
                        });
                    }
                    if let ModelEdit::RetireEmptyChannel { home, .. }
                    | ModelEdit::RetireUnnamedChannel { home, .. } = &request
                    {
                        let _ = updates.send_blocking(ModelUpdate::RetirementFailed {
                            channel: home.channel,
                            error: error.to_string(),
                        });
                    }
                    if let (ModelEdit::ReopenProject { repository, .. }, Some(reopen)) =
                        (request, reopen)
                    {
                        let _ = updates.send_blocking(ModelUpdate::ReopenFailed {
                            reopen,
                            registry: mirror.identity(),
                            repository: repository.clone(),
                            error: error.to_string(),
                        });
                    }
                    if let Some(pick) = publication.device_project_pick
                        && let Some(registry) = mirror.identity()
                    {
                        let _ = updates.send_blocking(ModelUpdate::DeviceProjectPicked {
                            pick,
                            registry,
                            result: Err(error.to_string()),
                        });
                    }
                    // A final refusal settles this edit. Keep draining the queue
                    // on the same connection.
                    continue;
                }
                if publication
                    .device_project_pick
                    .as_ref()
                    .is_some_and(|pick| pick.is_withdrawn())
                {
                    // Cancel hung up to withdraw this open.
                    *pending = None;
                    return Ok(());
                }
                return Err(error.to_string());
            }
        }
    }
}

#[cfg(test)]
fn send(
    client: &mut ControlClient,
    edit: ModelEdit,
    seed_attempt: Option<uuid::Uuid>,
    updates: &async_channel::Sender<ModelUpdate>,
) -> Result<(), ControlError> {
    let publication = ModelRequest {
        seed_attempt,
        ..edit.into()
    };
    send_with_mirror(client, &publication, updates, &mut Mirror::default())
}

const VIEW_CONFLICT_RETRIES: u64 = 8;

fn send_with_mirror(
    client: &mut ControlClient,
    publication: &ModelRequest,
    updates: &async_channel::Sender<ModelUpdate>,
    mirror: &mut Mirror,
) -> Result<(), ControlError> {
    use crate::workspace_model::views::{Change, Scope, View};
    let mut request = publication.edit.clone();
    let reopen = publication.reopen.as_ref();
    // A retained placement removal has no daemon-side source predicate.
    // Check the descriptor before the first write too: a cold conversion
    // of the registry can reuse a revision held in the saved workspace.
    if let Some((_, before)) = &publication.placement_close
        && let ModelEdit::ChangeView {
            scope,
            operation,
            change,
            expected_revision,
        } = &mut request
    {
        let (view, sequence) = client.read_workspace_view(scope.clone())?;
        let views = mirror.install_at(scope.clone(), view.clone(), sequence);
        if !view_holds_removal_source(view.as_ref(), before) {
            let _ = updates.send_blocking(ModelUpdate::ScopeConflicted {
                identity: mirror.identity(),
                scope: scope.clone(),
                operation: *operation,
                change: change.clone(),
                views,
                error: crate::workspace_model::views::REMOVAL_SOURCE_CONFLICT.into(),
            });
            return Ok(());
        }
        *expected_revision = view.map_or(0, |view| view.revision);
    }
    let source_absent = |change: &Change, view: Option<&View>| {
        !publication.may_have_been_sent
            && super::shared_views::peer_transfer_presentation(change).is_some_and(|card| {
                view.is_none_or(|view| !view.panes.iter().any(|pane| pane.id == card))
            })
    };
    let mut absent_before_write = None;
    let mut conflicts = 0;
    let mut title_busy = 0;
    let receipt = loop {
        let result = match (&request, reopen) {
            (
                ModelEdit::ReopenProject {
                    repository,
                    name,
                    kind,
                },
                Some(reopen),
            ) => client.reopen_observed_project(
                repository.clone(),
                name.clone(),
                *kind,
                reopen.observed_close,
            ),
            _ => client.apply_workspace_edit(request.clone()),
        };
        // Before the window can hear the answer and settle the pick.
        if let Some(pick) = &publication.device_project_pick {
            pick.answered();
        }
        match result {
            Ok(receipt) => break receipt,
            Err(ControlError::Remote {
                code: crate::terminal::ipc::ProtocolErrorCode::QueueFull,
                retryable: true,
                ..
            }) if matches!(&request, ModelEdit::SuggestConversationTitle { .. }) => {
                title_busy += 1;
                if title_busy < 3 {
                    std::thread::sleep(Duration::from_millis(20 * title_busy));
                    continue;
                }
                let _ = updates.send_blocking(ModelUpdate::RestoreCanonicalTitle);
                let _ = updates.send_blocking(ModelUpdate::TitleDeferred(request));
                return Ok(());
            }
            Err(mut error) => {
                let (
                    ControlError::Remote {
                        code: crate::terminal::ipc::ProtocolErrorCode::ViewConflict,
                        retryable,
                        ..
                    },
                    ModelEdit::ChangeView {
                        scope,
                        operation,
                        change,
                        expected_revision,
                    },
                ) = (&mut error, &mut request)
                else {
                    return Err(error);
                };
                conflicts += 1;
                let exhausted = conflicts > VIEW_CONFLICT_RETRIES;
                let removal = matches!(change, Change::Remove { .. } | Change::RemoveSource { .. });
                if exhausted && !removal {
                    // The daemon refused the last write. Settle it through the
                    // publisher's refusal path so later edits can proceed.
                    *retryable = false;
                    return Err(error);
                }
                if !exhausted {
                    std::thread::sleep(Duration::from_millis(20 * conflicts));
                }
                let (view, read_sequence) = match client.read_workspace_view(scope.clone()) {
                    Ok(current) => current,
                    Err(_) if removal => {
                        // The write was refused. Failure to refresh its
                        // scope does not renew the removal on reconnect.
                        let _ = updates.send_blocking(ModelUpdate::ViewRefused {
                            scope: scope.clone(),
                            operation: *operation,
                            error: error.to_string(),
                        });
                        return Ok(());
                    }
                    Err(read_error) => return Err(read_error),
                };
                let scoped = WorkspaceModel {
                    views: view.clone().into_iter().collect(),
                    ..Default::default()
                };
                let original = match change {
                    Change::RemoveSource { before, .. } => Some(&*before),
                    Change::Remove { .. } => publication
                        .placement_close
                        .as_ref()
                        .map(|(_, pane)| pane.as_ref()),
                    _ => None,
                };
                let removal_changed = removal
                    && !original
                        .is_some_and(|before| view_holds_removal_source(view.as_ref(), before));
                if exhausted || removal_changed || source_update_conflicts(&scoped, scope, change) {
                    let views = mirror.install_at(scope.clone(), view, read_sequence);
                    let _ = updates.send_blocking(ModelUpdate::ScopeConflicted {
                        identity: mirror.identity(),
                        scope: scope.clone(),
                        operation: *operation,
                        change: change.clone(),
                        views,
                        error: error.to_string(),
                    });
                    return Ok(());
                }
                if publication.peer_presentation_retry
                    && let Change::Update { before, pane } = change
                    && let Some(current) = view
                        .as_ref()
                        .and_then(|view| view.panes.iter().find(|current| current.id == pane.id))
                {
                    // Another window may have edited the destination since
                    // its owner was read. Recheck the editable fields.
                    *pane = super::shared_views::moved_presentation(before, pane, current);
                    before.clone_from(current);
                }
                absent_before_write = source_absent(change, view.as_ref()).then_some(read_sequence);
                mirror.install_at(scope.clone(), view.clone(), read_sequence);
                *expected_revision = view.as_ref().map_or(0, |view| view.revision);
            }
        }
    };
    let applied = mirror.apply(&request, &receipt.effects);
    let mut views = applied.changes;
    views.sequence = receipt.sequence;
    let mut scopes: Vec<Scope> = applied.unresolved;
    // An operation replay may have no new effects. Its acknowledgment still
    // settles the exact pending intent against current scoped authority.
    if receipt.effects.views.is_empty() {
        match &request {
            ModelEdit::SeedView { scope, .. } => scopes.push(scope.clone()),
            ModelEdit::ChangeView { scope, change, .. } => {
                scopes.push(scope.clone());
                if let Change::Transfer { destination, .. } = change
                    && destination != scope
                {
                    scopes.push(destination.clone());
                }
            }
            _ => {}
        }
    }
    // A scoped read on either side of the write can prove absence only at
    // the receipt's sequence. Keep the pre-write proof when a later read
    // observes unrelated workspace changes.
    let empty_receipt = receipt.effects.views.is_empty();
    let mut moved_noop = empty_receipt && absent_before_write == Some(receipt.sequence);
    for scope in scopes {
        let (view, read_sequence) = client.read_workspace_view(scope.clone())?;
        moved_noop |= empty_receipt
            && read_sequence == receipt.sequence
            && matches!(&request, ModelEdit::ChangeView { scope: source, change, .. }
                if *source == scope && source_absent(change, view.as_ref()));
        let installed = mirror.install_at(scope, view, read_sequence);
        views.observed.extend(installed.observed);
        views.views.extend(installed.views);
        views.removed.extend(installed.removed);
        views.absent.extend(installed.absent);
    }
    if moved_noop {
        // A complete read identifies the new owner.
        let model = client.read_workspace_model()?;
        let _ = updates.send_blocking(ModelUpdate::Read(model));
    }
    let project_answer = publication.device_project_pick.as_ref().map(|pick| {
        let opened = receipt
            .effects
            .projects
            .iter()
            .any(|row| row.repository == pick.repository);
        ModelUpdate::DeviceProjectPicked {
            pick: Arc::clone(pick),
            registry: receipt.identity,
            result: opened
                .then_some(())
                .ok_or_else(|| "The project closed while it was opening. Open it again.".into()),
        }
    });
    let update = if let Some(attempt) = publication.seed_attempt {
        ModelUpdate::SeedCommitted {
            attempt,
            receipt,
            edit: request,
            views,
        }
    } else if let Some(reopen) = reopen {
        ModelUpdate::ReopenCommitted {
            reopen: Arc::clone(reopen),
            receipt,
            edit: request,
            views,
        }
    } else if moved_noop {
        ModelUpdate::MovedPresentationNoop {
            receipt,
            edit: request,
            views,
        }
    } else {
        ModelUpdate::Committed {
            receipt,
            edit: request,
            views,
        }
    };
    let _ = updates.send_blocking(update);
    if let Some(answer) = project_answer {
        let _ = updates.send_blocking(answer);
    }
    Ok(())
}

fn view_holds_removal_source(
    view: Option<&crate::workspace_model::views::View>,
    before: &crate::workspace_model::views::Pane,
) -> bool {
    view.is_some_and(|view| {
        let mut sources = view.panes.iter().filter(|pane| pane.id == before.id);
        sources
            .next()
            .is_some_and(|pane| crate::workspace_model::views::same_removal_source(before, pane))
            && sources.next().is_none()
    })
}

pub(in crate::app) fn source_update_conflicts(
    model: &WorkspaceModel,
    scope: &crate::workspace_model::views::Scope,
    change: &crate::workspace_model::views::Change,
) -> bool {
    use crate::workspace_model::views::{Change, updates_source};
    let (Change::Update { before, pane } | Change::UpdateTerminalSource { before, pane, .. }) =
        change
    else {
        return false;
    };
    match model.views.iter().find(|view| &view.scope == scope) {
        Some(view) => view.source_update_conflicts(before, pane),
        None => updates_source(before, pane),
    }
}

/// What adopting one shared row asked of the window.
enum Adoption {
    /// The window's own store changed.
    Applied,
    /// A repository has to be read before the row can be shown.
    Opening(Task<Message>),
    /// Nothing this window can show yet; the row is retained in the model and
    /// reconsidered on the next reconciliation.
    Retained,
}

/// Absence candidates only; the caller retains deletion/republish policy.
/// Shared IDs include rows skipped during adoption. Local order and duplicate
/// entries remain authoritative for the later action loop.
fn channels_absent_from_model(
    local: &[ProjectChannel],
    shared: &[ModelChannel],
) -> Vec<(ChannelId, bool)> {
    let shared_ids = shared
        .iter()
        .map(|channel| channel.id)
        .collect::<HashSet<_>>();
    local
        .iter()
        .filter(|channel| !shared_ids.contains(&channel.id))
        .map(|channel| (channel.id, channel.shared))
        .collect()
}

impl Cagents {
    fn forget_agent_presentation(&mut self, id: crate::model::AgentId) {
        self.chrome_ui.agent_labels.remove(&id);
        self.chrome_ui
            .agent_title_sources
            .remove(&CardId::from_uuid(id.as_uuid()));
    }

    pub(super) fn reorder_sidebar_member(
        &mut self,
        project: crate::model::ProjectId,
        source: crate::sidebar::SelectionRow,
        before: Option<crate::sidebar::SelectionRow>,
    ) -> Task<Message> {
        use crate::workspace_model::{ModelEdit, NavigationItem};
        if self.refuse_workspace_write() {
            return Task::none();
        }
        let Some(entity) = self.sidebar_model.project(project) else {
            return Task::none();
        };
        let item = |row| match row {
            crate::sidebar::SelectionRow::Channel(id) => entity
                .channels
                .iter()
                .find(|row| {
                    row.id == id && row.deletion != Some(crate::sidebar::RowDeletion::Deleting)
                })
                .map(|row| NavigationItem::Channel(row.id)),
            crate::sidebar::SelectionRow::Worktree(owner, id) if owner == project => entity
                .worktrees
                .iter()
                .find(|row| {
                    row.id == id && row.deletion != Some(crate::sidebar::RowDeletion::Deleting)
                })
                .map(|row| NavigationItem::Worktree(row.path.clone())),
            _ => None,
        };
        let Some(source) = item(source) else {
            return Task::none();
        };
        let before = match before {
            Some(row) => match item(row) {
                Some(item) => Some(item),
                None => return Task::none(),
            },
            None => None,
        };
        if before.as_ref() == Some(&source) {
            return Task::none();
        }
        let mut fallback: Vec<_> = crate::sidebar::channels_in_display_order(
            entity
                .channels
                .iter()
                .filter(|row| row.deletion != Some(crate::sidebar::RowDeletion::Deleting)),
        )
        .into_iter()
        .map(|row| NavigationItem::Channel(row.id))
        .chain(
            crate::sidebar::worktrees_in_display_order(
                entity,
                self.settings.worktree_sort,
                entity
                    .worktrees
                    .iter()
                    .filter(|row| row.deletion != Some(crate::sidebar::RowDeletion::Deleting)),
            )
            .into_iter()
            .map(|row| NavigationItem::Worktree(row.path.clone())),
        )
        .collect();
        crate::sidebar::apply_navigation_order(
            &mut fallback,
            &entity.navigation_order,
            Clone::clone,
        );
        let edit = ModelEdit::ReorderNavigation {
            repository: entity.repository.clone(),
            source,
            before,
            fallback,
        };
        self.publish_model_edit(edit);
        Task::none()
    }

    fn newer_live_ancestors(&self, sequence: u64) -> (HashSet<ChannelId>, HashSet<PathBuf>) {
        let mut protected_channels = HashSet::new();
        let mut protected_projects = HashSet::new();
        for (scope, observed) in &self.shared_views.view_sequences {
            if *observed <= sequence
                || !self
                    .workspace_model
                    .views
                    .iter()
                    .any(|view| &view.scope == scope)
            {
                continue;
            }
            match scope {
                crate::workspace_model::views::Scope::Channel(id) => {
                    protected_channels.insert(*id);
                    if let Some(channel) = self.workspace_model.channel(*id) {
                        protected_projects.insert(channel.repository.clone());
                    }
                }
                crate::workspace_model::views::Scope::Worktree { repository, .. } => {
                    protected_projects.insert(repository.clone());
                }
            }
        }
        for (key, observed) in &self.shared_views.metadata_revisions {
            if *observed <= sequence {
                continue;
            }
            match key {
                MetadataKey::Channel(id) => {
                    if let Some(channel) = self.workspace_model.channel(*id) {
                        protected_projects.insert(channel.repository.clone());
                    }
                }
                MetadataKey::Navigation(repository) => {
                    if self
                        .workspace_model
                        .navigation_orders
                        .iter()
                        .any(|order| &order.repository == repository)
                    {
                        protected_projects.insert(repository.clone());
                    }
                }
                _ => {}
            }
        }
        (protected_channels, protected_projects)
    }

    /// Keep complete view/agent snapshots ordered independently of observed
    /// metadata edges. A title/rank/project edge has no replacement pane data.
    pub(super) fn install_workspace_model_snapshot(&mut self, mut model: WorkspaceModel) -> bool {
        fn open_panes(model: &WorkspaceModel) -> HashSet<CardId> {
            model
                .views
                .iter()
                .flat_map(|view| view.panes.iter().map(|pane| pane.id))
                .collect()
        }

        fn closed_panes<'a>(
            model: &'a WorkspaceModel,
            open: &'a HashSet<CardId>,
        ) -> impl Iterator<Item = CardId> + 'a {
            model
                .views
                .iter()
                .flat_map(|view| view.retired.iter().copied())
                .filter(move |id| !open.contains(id))
        }

        let same_registry = model.identity == self.workspace_model.identity;
        let snapshot_sequence = model.sequence;
        let mut snapshot_closed = None;
        if !same_registry {
            self.browser_agents.forget_registry();
            self.shared_views.automation_interaction = Default::default();
            self.shared_views.snapshot_sequence = 0;
            self.shared_views.metadata_revisions.clear();
            self.shared_views.automation_agent_floor = 0;
            self.clear_withdrawn_automation_agents();
            self.shared_views.view_sequences.clear();
            self.shared_views.scope_absences.clear();
            self.shared_views.closed.clear();
            self.shared_views.terminal_retirements.clear();
            // A different registry has not heard this window's order, and
            // its order is the one to show.
            self.shared_views.project_order_offered = false;
            self.shared_views.project_moves_in_flight = 0;
            self.shared_views.deferred_project_order = None;
        } else if model.sequence < self.shared_views.snapshot_sequence {
            return false;
        } else if model.sequence < self.workspace_model.sequence
            || self
                .shared_views
                .view_sequences
                .values()
                .any(|sequence| *sequence > model.sequence)
            || self
                .shared_views
                .scope_absences
                .values()
                .any(|sequence| *sequence > model.sequence)
        {
            // A reconnect baseline can race a newer publisher receipt or a
            // scoped read taken ahead of the last processed model edge. Keep
            // each newer row while still installing unrelated changes this
            // complete read recovered during the lost connection.
            // Only the incoming snapshot can distinguish a transfer's source
            // tombstone from a closed pane. The newer reads may have removed
            // the source before the matching destination arrived.
            snapshot_closed = Some(closed_panes(&model, &open_panes(&model)).collect::<Vec<_>>());
            let sequence = model.sequence;
            let (protected_channels, protected_projects) = self.newer_live_ancestors(sequence);
            let newer = |key: &MetadataKey| {
                self.shared_views
                    .metadata_revisions
                    .get(key)
                    .is_some_and(|held| *held > sequence)
            };
            // A newer child proves its ancestors exist, not that their cached
            // metadata is newer. Only each row's own clock can replace a row
            // present in the reconnect baseline.
            for project in &self.workspace_model.projects {
                if newer(&MetadataKey::Project(project.repository.clone()))
                    || (protected_projects.contains(&project.repository)
                        && model.project(&project.repository).is_none())
                {
                    model
                        .projects
                        .retain(|held| held.repository != project.repository);
                    model.projects.push(project.clone());
                }
            }
            model.projects.retain(|project| {
                !newer(&MetadataKey::Project(project.repository.clone()))
                    || self.workspace_model.project(&project.repository).is_some()
            });
            for path in &self.workspace_model.closed_projects {
                if newer(&MetadataKey::Project(path.clone()))
                    && !model.closed_projects.contains(path)
                {
                    model.closed_projects.push(path.clone());
                }
            }
            model.closed_projects.retain(|path| {
                !protected_projects.contains(path)
                    && (!newer(&MetadataKey::Project(path.clone()))
                        || self.workspace_model.closed_projects.contains(path))
            });
            for channel in &self.workspace_model.channels {
                if newer(&MetadataKey::Channel(channel.id))
                    || (protected_channels.contains(&channel.id)
                        && model.channel(channel.id).is_none())
                {
                    model.channels.retain(|held| held.id != channel.id);
                    model.channels.push(channel.clone());
                }
            }
            model.channels.retain(|channel| {
                !newer(&MetadataKey::Channel(channel.id))
                    || self.workspace_model.channel(channel.id).is_some()
            });
            let newer_automation_inventory = sequence < self.shared_views.automation_agent_floor;
            if newer_automation_inventory {
                // The execution stream has already folded later withdrawals.
                // Keep its automation inventory from a snapshot taken earlier,
                // while still merging unrelated ordinary agents by their keys.
                model.agents.retain(|agent| !automation_agent(agent));
            }
            for agent in &self.workspace_model.agents {
                if newer(&MetadataKey::Agent(agent.id))
                    || (newer_automation_inventory && automation_agent(agent))
                {
                    model.agents.retain(|held| held.id != agent.id);
                    model.agents.push(agent.clone());
                }
            }
            model.agents.retain(|agent| {
                !newer(&MetadataKey::Agent(agent.id))
                    || self
                        .workspace_model
                        .agents
                        .iter()
                        .any(|held| held.id == agent.id)
            });
            for order in &self.workspace_model.navigation_orders {
                if newer(&MetadataKey::Navigation(order.repository.clone())) {
                    model
                        .navigation_orders
                        .retain(|held| held.repository != order.repository);
                    model.navigation_orders.push(order.clone());
                }
            }
            if newer(&MetadataKey::ProjectOrder) {
                model.project_order = self.workspace_model.project_order.clone();
            }
            if newer(&MetadataKey::BrowserAgents) {
                model.browser_agents = self.workspace_model.browser_agents.clone();
            }
            model.navigation_orders.retain(|order| {
                !newer(&MetadataKey::Navigation(order.repository.clone()))
                    || self
                        .workspace_model
                        .navigation_orders
                        .iter()
                        .any(|held| held.repository == order.repository)
            });
            model.views.retain(|view| {
                self.shared_views
                    .scope_absences
                    .get(&view.scope)
                    .is_none_or(|absence| *absence <= sequence)
            });
            for view in &self.workspace_model.views {
                let previous = model.views.iter().find(|held| held.scope == view.scope);
                let preserve = previous.is_some_and(|held| held.revision < view.revision)
                    || (previous.is_none()
                        && self
                            .shared_views
                            .view_sequences
                            .get(&view.scope)
                            .is_some_and(|held| *held > sequence));
                if preserve {
                    model.views.retain(|held| held.scope != view.scope);
                    model.views.push(view.clone());
                }
            }
            model.sequence = model.sequence.max(self.workspace_model.sequence);
        }
        if self.shared_views.project_moves_in_flight > 0 {
            // A read taken before the registry answered this window's move
            // would put the project back until the answer arrives. It may
            // also hold a later move from another window, so it is kept for
            // when the answer arrives.
            let read = std::mem::replace(
                &mut model.project_order,
                self.workspace_model.project_order.clone(),
            );
            self.shared_views.deferred_project_order = Some((snapshot_sequence, read));
        }
        // `model.sequence` may retain a newer receipt's high watermark; the
        // caller's original read sequence is the complete baseline's floor.
        self.shared_views.snapshot_sequence =
            self.shared_views.snapshot_sequence.max(snapshot_sequence);
        self.browser_agents.known_through(snapshot_sequence);
        let floor = self.shared_views.snapshot_sequence;
        self.shared_views
            .metadata_revisions
            .retain(|_, sequence| *sequence > floor);
        // The complete model covers every scope, including scopes it lacks.
        // Only observations newer than that model can affect a later merge.
        for observations in [
            &mut self.shared_views.view_sequences,
            &mut self.shared_views.scope_absences,
        ] {
            observations.retain(|_, sequence| *sequence > floor);
            if observations.len() < observations.capacity() / 4 {
                observations.shrink_to_fit();
            }
        }
        if snapshot_closed
            .as_ref()
            .is_none_or(|closed| !closed.is_empty())
            || !self.shared_views.terminal_retirements.is_empty()
        {
            let open = open_panes(&model);
            self.shared_views
                .terminal_retirements
                .retain(|id, _| !open.contains(id));
            if let Some(closed) = snapshot_closed {
                self.shared_views
                    .closed
                    .extend(closed.into_iter().filter(|id| !open.contains(id)));
            } else {
                self.shared_views.closed.extend(closed_panes(&model, &open));
            }
        }
        // Fence what this snapshot fences before anything publishes against
        // it. Only projection lifts a fence, with the aliases it recomputes.
        let display_index = crate::workspace_model::views::ManagedDisplayIndex::new(&model);
        let fenced =
            super::shared_views::quarantined_managed_panes(&model, &model.views, &display_index);
        self.shared_views.quarantined.extend(fenced);
        let pending_reopen = same_registry
            && (!self.project_ui.reopening.is_empty()
                || !self.project_ui.resolving_picks.is_empty()
                || !self.project_ui.published_reopens.is_empty());
        for project in &model.projects {
            if pending_reopen
                && self
                    .workspace_model
                    .closed_projects
                    .contains(&project.repository)
            {
                self.observe_project_reopened(&project.repository);
            }
            if self.project_ui.closed.remove(&project.repository) {
                self.cancel_shared_project_close(&project.repository);
            }
        }
        self.shared_views
            .automation_interaction
            .observe_agents(&model.agents);
        let inventory = model
            .agents
            .iter()
            .map(|agent| agent.id)
            .collect::<HashSet<_>>();
        if same_registry {
            let withdrawn = self
                .workspace_model
                .agents
                .iter()
                .filter(|agent| !inventory.contains(&agent.id))
                .cloned()
                .collect::<Vec<_>>();
            for agent in withdrawn {
                self.forget_agent_presentation(agent.id);
                self.remember_withdrawn_automation_agent(agent);
            }
        }
        for id in inventory {
            self.forget_withdrawn_automation_agent(id);
        }
        self.workspace_model = model.into();
        self.channel_ui.strip_adoption_pending = true;
        true
    }

    pub(super) fn apply_workspace_model_update(&mut self, update: ModelUpdate) -> Task<Message> {
        self.apply_workspace_model_update_effect(update).0
    }

    /// Applies a run of shared model updates in order, then reconciles once.
    ///
    /// An edge's complete reconciliation brings the whole window up to date
    /// with the model as it then stands, and saves. A later edge in the same
    /// run supersedes that state, so reconciling after each edge does the
    /// same complete pass once per edge for a result only the last pass
    /// keeps: in a large workspace, an agent spawn's edges, or a startup's
    /// seeds and their receipts, held the window for a reconciliation apiece.
    /// Within a run, each edge still installs its rows and settles its own
    /// intent as it arrives, and consecutive edges share the reconciliation
    /// they owe. Any other update first has what is owed done, so it meets
    /// the window as it would after the edges before it, one at a time.
    pub(super) fn apply_workspace_model_updates(
        &mut self,
        updates: Vec<ModelUpdate>,
    ) -> (Task<Message>, Projection) {
        // A run dispatched within another's handler keeps its own account.
        let enclosing = self.observed_run.replace(ObservedRun::default());
        let mut tasks = Vec::with_capacity(updates.len() + 1);
        let mut projection = Projection::Unchanged;
        // Each update's own work, apart from the reconciliation the run
        // settles, which is timed as its own stages.
        let mut phase = WorkspaceProjectionTiming::new(true);
        for update in updates {
            if !defers_reconciliation(&update) {
                projection = projection.widen(self.settle_observed_run(&mut tasks));
                phase.mark("run_settle");
            }
            let (task, applied) = self.apply_workspace_model_update_projection(update);
            tasks.push(task);
            projection = projection.widen(applied);
            phase.mark("edge_apply");
        }
        projection = projection.widen(self.settle_observed_run(&mut tasks));
        phase.mark("run_settle");
        self.observed_run = enclosing;
        if enclosing.is_none() {
            tasks.push(self.settle_fresh_chat_starts());
            tasks.push(self.settle_pane_resumes());
        }
        (Task::batch(tasks), projection)
    }

    /// Does what the run has owed so far: the complete reconciliation its
    /// edges deferred, then a notification activation that waited for it.
    fn settle_observed_run(&mut self, tasks: &mut Vec<Task<Message>>) -> Projection {
        let Some(owed) = self.observed_run else {
            return Projection::Unchanged;
        };
        if owed.reconcile {
            tasks.push(self.reconcile_workspace_model());
        }
        if owed.activation {
            tasks.push(self.retry_notification_activation());
        }
        self.observed_run = Some(ObservedRun::default());
        if owed.reconcile {
            Projection::Full
        } else {
            Projection::Unchanged
        }
    }

    /// Whether a view receipt for `scope` may retire a candidate channel by
    /// reading which work the window's channels hold: the receipt's own
    /// scope, or a candidate whose view is already held empty.
    fn retirement_reads_channels(&self, scope: &crate::workspace_model::views::Scope) -> bool {
        use crate::workspace_model::views::Scope;
        self.channel_ui.retire_candidates.keys().any(|home| {
            let channel = Scope::Channel(home.channel);
            channel == *scope
                || self
                    .workspace_model
                    .views
                    .iter()
                    .any(|view| view.scope == channel && view.panes.is_empty())
        })
    }

    /// The complete reconciliation after a canonical edge, which a run of
    /// updates owes until its next update of another kind or its end;
    /// outside a run it runs now.
    fn reconcile_after_edge(&mut self) -> Task<Message> {
        match &mut self.observed_run {
            Some(owed) => {
                owed.reconcile = true;
                Task::none()
            }
            None => self.reconcile_workspace_model(),
        }
    }

    /// Gives the application an explicit tail budget. Only a proven
    /// presentation change may avoid structural sidebar/ownership work.
    pub(super) fn apply_workspace_model_update_projection(
        &mut self,
        update: ModelUpdate,
    ) -> (Task<Message>, Projection) {
        let (task, projection) = self.apply_workspace_model_update_rows(update);
        // Agent panes the update listed, or panes waiting for it to say
        // whose they are.
        let (settled, settled_projection) = self.settle_browser_agents();
        // An update that settled nothing keeps its own task as it is.
        let task = if settled.units() == 0 {
            task
        } else {
            Task::batch([task, settled])
        };
        let task = if self.observed_run.is_some() {
            task
        } else {
            let fresh = self.settle_fresh_chat_starts();
            let resumed = self.settle_pane_resumes();
            if fresh.units() == 0 && resumed.units() == 0 {
                task
            } else {
                Task::batch([task, fresh, resumed])
            }
        };
        (task, projection.widen(settled_projection))
    }

    fn apply_workspace_model_update_rows(
        &mut self,
        update: ModelUpdate,
    ) -> (Task<Message>, Projection) {
        // Another client's move of a pane out of the channel this window
        // shows, read before the move empties it here. Both reads are of the
        // window's channels, which in a run hold only the edges reconciled so
        // far: a move out of the shown channel first settles what the edges
        // before it owe, so it meets the window as it would alone.
        let mut tasks = Vec::new();
        let mut settled = Projection::Unchanged;
        let departure = match &update {
            ModelUpdate::Changed { edit, changes, .. }
                if changes
                    .identity
                    .is_none_or(|identity| identity == self.workspace_model.identity) =>
            {
                if self.moves_out_of_shown_channel(edit) {
                    settled = self.settle_observed_run(&mut tasks);
                }
                self.pane_departure(edit)
            }
            _ => None,
        };
        let (task, projection) = self.project_workspace_model_update(update);
        let projection = projection.widen(settled);
        // An update that settled nothing keeps its own task as it is.
        let task = if tasks.is_empty() {
            task
        } else {
            tasks.push(task);
            Task::batch(std::mem::take(&mut tasks))
        };
        let Some(departure) = departure else {
            return (task, projection);
        };
        tasks.push(task);
        // The departure reads where the edit put the pane, which only the
        // reconciliation the edge owes writes into the window's channels; in
        // a run that reconciliation would otherwise wait for the run's end.
        let projection = projection.widen(self.settle_observed_run(&mut tasks));
        let active = self.durable.active_channel;
        tasks.push(self.pane_departed(departure));
        // Following changes which channel the window shows, which only the
        // full projection carries through to the sidebar and chrome.
        let projection = if self.durable.active_channel == active {
            projection
        } else {
            Projection::Full
        };
        (Task::batch(tasks), projection)
    }

    fn project_workspace_model_update(
        &mut self,
        update: ModelUpdate,
    ) -> (Task<Message>, Projection) {
        // A registry receipt can arrive after this scope began another seed.
        // Fence it before installing rows or capturing any projection source.
        let update = match update {
            ModelUpdate::MovedPresentationNoop {
                receipt,
                edit,
                views,
            } => {
                if self.workspace_model.observes_registry(receipt.identity)
                    && let ModelEdit::ChangeView { operation, .. } = &edit
                {
                    self.allow_peer_presentation_retry(*operation);
                }
                ModelUpdate::Committed {
                    receipt,
                    edit,
                    views,
                }
            }
            ModelUpdate::ReopenCommitted {
                reopen,
                receipt,
                edit,
                views,
            } => {
                if !self.workspace_model.observes_registry(receipt.identity) {
                    return (Task::none(), Projection::Unchanged);
                }
                if let ModelEdit::ReopenProject { repository, .. } = &edit {
                    self.settle_project_reopen(repository, &reopen);
                }
                ModelUpdate::Committed {
                    receipt,
                    edit,
                    views,
                }
            }
            ModelUpdate::SeedCommitted {
                attempt,
                receipt,
                edit,
                views,
            } => {
                let ModelEdit::SeedView { scope, .. } = &edit else {
                    return (Task::none(), Projection::Unchanged);
                };
                if self.shared_views.seed_attempts.get(scope) != Some(&attempt) {
                    return (Task::none(), Projection::Unchanged);
                }
                ModelUpdate::Committed {
                    receipt,
                    edit,
                    views,
                }
            }
            update => update,
        };
        trace_edge(&update);
        // A receipt answers this window's change of a channel's name whichever
        // registry sent it: no other answer follows one from a registry the
        // window has since left. The latest one's receipt, from the registry
        // the window is in, also puts the channel's row past every older
        // model, so none of them shows the title before it afterwards.
        if let ModelUpdate::Committed {
            edit: ModelEdit::RetitleChannel { id, .. },
            ..
        } = &update
        {
            self.note_channel_retitle_answered(*id);
        }
        let foreign = match &update {
            ModelUpdate::Committed { receipt, .. } => {
                receipt.identity != self.workspace_model.identity
            }
            ModelUpdate::Changed { changes, .. } => changes
                .identity
                .is_some_and(|identity| identity != self.workspace_model.identity),
            _ => false,
        };
        if foreign {
            return (Task::none(), Projection::Unchanged);
        }
        if let ModelUpdate::Changed { sequence, .. } = &update {
            // The observer delivers every edge in order, each with the agent
            // panes when it changes them.
            self.browser_agents.known_through(*sequence);
        }
        let update = match update {
            ModelUpdate::Committed {
                receipt,
                edit,
                views,
            } if self.receipt_confirms_held_project(&edit, &receipt.effects, &views) => {
                tracing::trace!(target: "cagents::workspace_projection", selected = true, "Confirmed a held project");
                // Only the metadata clock advances: the row is the one held.
                let installed = self.install_changed_edge(
                    receipt.sequence,
                    &edit,
                    EdgeChanges {
                        identity: Some(receipt.identity),
                        views,
                        effects: receipt.effects,
                    },
                );
                return (installed.unwrap_or_else(Task::none), Projection::Unchanged);
            }
            update => update,
        };
        match self.presentation_scope_for_update(&update) {
            Ok(scope) => {
                tracing::trace!(target: "cagents::workspace_projection", selected = true, "Projecting shared presentation");
                return self.apply_presentation_model_update(update, scope);
            }
            Err(reason) => {
                tracing::trace!(target: "cagents::workspace_projection", selected = false, reason, "Projecting shared model")
            }
        }
        if let ModelUpdate::Changed {
            sequence,
            edit,
            changes,
        } = update
        {
            return self.apply_changed_edge(sequence, &edit, changes);
        }
        let (task, changed) = self.apply_workspace_model_update_full_effect(update);
        (
            task,
            if changed {
                Projection::Full
            } else {
                Projection::Unchanged
            },
        )
    }

    pub(super) fn apply_workspace_model_update_effect(
        &mut self,
        update: ModelUpdate,
    ) -> (Task<Message>, bool) {
        let (task, projection) = self.apply_workspace_model_update_projection(update);
        (task, projection != Projection::Unchanged)
    }

    /// Whether this window's own `OpenProject` receipt only confirms the
    /// project row the window already holds: no view, channel, agent or
    /// lifecycle effect, and the very row installed. Such a receipt changes
    /// nothing a reconciliation reads, and settles no intent this window keeps
    /// (a reopen does, and is a different edit), so it needs no projection.
    fn receipt_confirms_held_project(
        &self,
        edit: &ModelEdit,
        effects: &EditEffects,
        views: &ViewChanges,
    ) -> bool {
        let ModelEdit::OpenProject { repository, .. } = edit else {
            return false;
        };
        let [project] = effects.projects.as_slice() else {
            return false;
        };
        views.is_empty()
            && effects.views.is_empty()
            && effects.closed.is_empty()
            && effects.channels.is_empty()
            && effects.removed_projects.is_empty()
            && effects.removed_channels.is_empty()
            && effects.navigation_orders.is_empty()
            && effects.project_order.is_none()
            && effects.browser_agents.is_none()
            && effects.agents.is_empty()
            && effects.removed_agents.is_empty()
            && &project.repository == repository
            && self.workspace_model.project(repository) == Some(project)
            && !self.workspace_model.closed_projects.contains(repository)
    }

    fn presentation_scope_for_update(
        &self,
        update: &ModelUpdate,
    ) -> Result<crate::workspace_model::views::Scope, &'static str> {
        use crate::workspace_model::views::Change;
        // The active-strip projector can commit this draft through
        // apply_viewport before returning to the common projection tail.
        if self.settings_blur_pending() {
            return Err("a settings draft is leaving focus");
        }
        // The presentation proof compares this edge with a window already
        // reconciled to the model before it.
        if self.observed_run.is_some_and(|owed| owed.reconcile) {
            return Err("an earlier edge's reconciliation is owed");
        }
        let (edit, effects, changes, pending, identity) = match update {
            ModelUpdate::Committed {
                receipt,
                edit,
                views,
            } => {
                let ModelEdit::ChangeView { operation, .. } = edit else {
                    return Err("not a view update");
                };
                (
                    edit,
                    &receipt.effects,
                    views,
                    Some(*operation),
                    Some(receipt.identity),
                )
            }
            ModelUpdate::Changed { edit, changes, .. } => {
                // The observer can win the race against our receipt. Its exact
                // operation may project through the held overlay, but only
                // the publisher receipt below acknowledges that intent.
                let pending = match edit {
                    ModelEdit::ChangeView {
                        operation,
                        scope,
                        change,
                        ..
                    } if self
                        .shared_views
                        .pending
                        .iter()
                        .any(|(id, owner, captured)| {
                            id == operation && owner == scope && captured == change
                        }) =>
                    {
                        Some(*operation)
                    }
                    _ => None,
                };
                (
                    edit,
                    &changes.effects,
                    &changes.views,
                    pending,
                    changes.identity,
                )
            }
            _ => return Err("not a scoped edge"),
        };
        if identity != Some(self.workspace_model.identity) {
            return Err("no matching registry authority");
        }
        let ModelEdit::ChangeView { scope, change, .. } = edit else {
            return Err("not a presentation update");
        };
        let Change::Update { before, pane } = change else {
            return Err("not a presentation update");
        };
        if before.id != pane.id
            || before.kind != pane.kind
            || before.scope != pane.scope
            || before.pending_terminal_start != pane.pending_terminal_start
        {
            return Err("requested source changed");
        }
        if !effects.closed.is_empty()
            || !effects.channels.is_empty()
            || !effects.projects.is_empty()
            || !effects.removed_channels.is_empty()
            || !effects.removed_projects.is_empty()
            || !effects.navigation_orders.is_empty()
            || effects.project_order.is_some()
            || effects.browser_agents.is_some()
            || !effects.agents.is_empty()
            || !effects.removed_agents.is_empty()
            || effects.views.len() > 1
            || effects
                .views
                .iter()
                .any(|revision| &revision.scope != scope || revision.after.is_none())
        {
            return Err("canonical metadata or lifecycle changed");
        }
        if changes.views.len() != 1
            || !changes.removed.is_empty()
            || !changes.absent.is_empty()
            || changes.views[0].scope != *scope
        {
            return Err("not one complete scope");
        }
        let mut held = self
            .workspace_model
            .views
            .iter()
            .filter(|view| &view.scope == scope);
        let Some(held_view) = held.next() else {
            return Err("scope is not held");
        };
        if held.next().is_some() {
            return Err("scope identity is ambiguous");
        }
        if let Some(operation) = pending
            && !self
                .shared_views
                .pending
                .iter()
                .any(|(id, owner, captured)| {
                    *id == operation && owner == scope && captured == change
                })
        {
            return Err("receipt does not acknowledge the held intent");
        }
        self.presentation_projection_ready(held_view, &changes.views[0], pending)?;
        Ok(scope.clone())
    }

    fn apply_presentation_model_update(
        &mut self,
        update: ModelUpdate,
        scope: crate::workspace_model::views::Scope,
    ) -> (Task<Message>, Projection) {
        let (sequence, edit, changes, operation) = match update {
            ModelUpdate::Committed {
                receipt,
                edit,
                views,
            } => {
                let operation = match &edit {
                    ModelEdit::ChangeView { operation, .. } => Some(*operation),
                    _ => None,
                };
                (
                    receipt.sequence,
                    edit,
                    EdgeChanges {
                        identity: Some(receipt.identity),
                        views,
                        effects: receipt.effects,
                    },
                    operation,
                )
            }
            ModelUpdate::Changed {
                sequence,
                edit,
                changes,
            } => (sequence, edit, changes, None),
            _ => unreachable!("only a proven scoped edge selects presentation projection"),
        };
        let active_primary = self.durable.active_channel.and_then(|id| {
            self.durable
                .channels
                .iter()
                .find(|channel| channel.id == id)
                .map(|channel| (id, self.channel_primary_chat(channel)))
        });
        let Some(installed) = self.install_changed_edge(sequence, &edit, changes) else {
            return (Task::none(), Projection::Unchanged);
        };
        if let Some(operation) = operation {
            self.acknowledge_view_edit(scope.clone(), Some(operation));
            self.retire_settled_empty_channels();
            self.retarget_transferred_pane_updates(None);
        }
        let projected = self.reconcile_shared_presentation(std::slice::from_ref(&scope));
        // A new view proof also wakes retained automatic names. These tails
        // inspect canonical open views and must run even for presentation-only
        // changes, just as they do after a complete reconciliation.
        let mut phase = WorkspaceProjectionTiming::new(true);
        let naming_source = Arc::downgrade(&self.durable);
        let openings = self.refresh_channel_title_suggestions();
        self.restore_channel_names();
        phase.mark("selected_naming");
        let names_unchanged = naming_source.as_ptr() == Arc::as_ptr(&self.durable);
        // Saving snapshots the active strip, even for an inactive scope.
        // Its normalized order can change which open chat inherits a manual
        // channel title. Closed-member pruning cannot change that primary.
        let active_primary_unchanged = active_primary
            == self.durable.active_channel.and_then(|id| {
                self.durable
                    .channels
                    .iter()
                    .find(|channel| channel.id == id)
                    .map(|channel| (id, self.channel_primary_chat(channel)))
            });
        let projection = if names_unchanged && active_primary_unchanged {
            Projection::ScopedChrome(self.presentation_chrome_cards(&scope))
        } else {
            // A retained name can belong to another channel; its cards need
            // the same chrome refresh as the complete projection.
            Projection::Chrome
        };
        if !matches!(projection, Projection::ScopedChrome(_))
            || !self.shared_views.adoptions.is_empty()
            || !self.shared_views.restorations.is_empty()
            || !self.shared_views.chat_adoptions.is_empty()
        {
            self.materialize_replica_snapshot();
        }
        (Task::batch([installed, projected, openings]), projection)
    }

    /// An explicit read can refresh only a registry the observer has joined.
    /// Within that registry, even an equal snapshot can restore optimistic
    /// local state after a refusal.
    fn apply_workspace_model_update_full_effect(
        &mut self,
        update: ModelUpdate,
    ) -> (Task<Message>, bool) {
        if let ModelUpdate::Read(model) = &update
            && (!self.workspace_model.observes_registry(model.identity)
                || model.sequence < self.shared_views.snapshot_sequence)
        {
            return (Task::none(), false);
        }
        // The observer repeats this on every reconnection attempt.
        if matches!(update, ModelUpdate::Unavailable(_)) && self.shared_views.registry_unavailable {
            return (Task::none(), false);
        }
        let task = self.apply_workspace_model_update_inner(update);
        self.adopt_strip_cards();
        (task, true)
    }

    fn apply_workspace_model_update_inner(&mut self, update: ModelUpdate) -> Task<Message> {
        match update {
            ModelUpdate::AgentLabels(labels) => {
                self.chrome_ui.agent_labels.extend(labels);
                // An activation that waited on this metadata has a new basis
                // even when the model sequence and local panes did not change.
                self.notification_ui.scope_changed();
                // Labels come just before the edges that carry their agents,
                // so in a run they share those edges' reconciliation.
                let reconcile = self.reconcile_after_edge();
                let activation = match &mut self.observed_run {
                    Some(owed) => {
                        owed.activation = true;
                        Task::none()
                    }
                    None => self.retry_notification_activation(),
                };
                Task::batch([reconcile, activation, self.sync_chrome()])
            }
            ModelUpdate::SeedCommitted { .. }
            | ModelUpdate::ReopenCommitted { .. }
            | ModelUpdate::MovedPresentationNoop { .. } => {
                unreachable!("scoped receipts are fenced before projection")
            }
            ModelUpdate::ConnectedClosed {
                model,
                closed,
                proof,
            } => {
                if model.identity == self.workspace_model.identity
                    && model.sequence < self.shared_views.snapshot_sequence
                {
                    return Task::none();
                }
                let was_reopening = self.shared_views.reopening.is_some();
                self.set_workspace_reopening(None);
                let reconciled = self.apply_connected_model(model, closed, proof.as_ref());
                if !was_reopening {
                    self.sweep_empty_channels();
                    return reconciled;
                }
                self.arm_reopening_chat_deadline();
                let channels = self.resume_workspace_channel_writes();
                let projects = self.resume_workspace_project_writes();
                let chats = self.resume_workspace_chat_transitions();
                self.sweep_empty_channels();
                self.retire_settled_empty_channels();
                // Publish any view changes unlocked by the resumed writes now
                // that reopening has finished and writes are admitted.
                self.publish_view_changes();
                Task::batch([reconciled, channels, projects, chats])
            }
            ModelUpdate::ConnectedReopening {
                model,
                closed,
                proof,
            } => {
                if self.durable.workspace_model_identity != Some(model.identity)
                    || (model.identity == self.workspace_model.identity
                        && (model.sequence < self.workspace_model.sequence
                            || model.sequence < self.shared_views.snapshot_sequence
                            || self
                                .shared_views
                                .view_sequences
                                .values()
                                .chain(self.shared_views.scope_absences.values())
                                .any(|sequence| *sequence > model.sequence)))
                {
                    self.set_workspace_reopening(Some(
                        super::shared_views::WorkspaceReopening::Unverified,
                    ));
                    self.validate_reopening_chat_proof(None);
                    return Task::none();
                }
                self.set_workspace_reopening(Some(
                    super::shared_views::WorkspaceReopening::Observed(proof.clone()),
                ));
                self.apply_connected_model(model, closed, Some(&proof))
            }
            ModelUpdate::PublisherConnected { identity, ready } => {
                let matches = !self.workspace_write_held()
                    && self.workspace_model.observes_registry(identity);
                let _ = ready.send(matches);
                Task::none()
            }
            ModelUpdate::Committed {
                receipt,
                edit,
                views,
            } => {
                if receipt.identity != self.workspace_model.identity {
                    return Task::none();
                }
                let operation = match &edit {
                    ModelEdit::ChangeView { operation, .. } => Some(*operation),
                    _ => None,
                };
                // Retiring reads the window's channels for work an emptied
                // view leaves behind, so in a run it needs the edges before
                // this receipt reconciled, as they would be one at a time.
                let mut settled = Vec::new();
                if let ModelEdit::ChangeView { scope, .. } = &edit
                    && self.retirement_reads_channels(scope)
                {
                    self.settle_observed_run(&mut settled);
                }
                let transferred =
                    operation.and_then(|id| self.shared_views.requested_transfer_card(id));
                let title = channel_title_only(&edit, &receipt.effects, &views);
                let Some(result) = self.install_changed_edge(
                    receipt.sequence,
                    &edit,
                    EdgeChanges {
                        identity: Some(receipt.identity),
                        views,
                        effects: receipt.effects,
                    },
                ) else {
                    return settled_tasks(settled);
                };
                match &edit {
                    ModelEdit::ChangeView { scope, .. } => {
                        self.acknowledge_view_edit(scope.clone(), operation);
                        self.retire_settled_empty_channels();
                        self.retarget_transferred_pane_updates(transferred);
                    }
                    ModelEdit::SeedView { scope, .. } => {
                        self.acknowledge_view_edit(scope.clone(), None);
                        self.retire_settled_empty_channels();
                    }
                    ModelEdit::CreateChannel { id, .. }
                        if self.workspace_model.channel(*id).is_none() =>
                    {
                        self.reject_move_back_channel(
                            *id,
                            "The destination channel was removed before the move could start"
                                .into(),
                        );
                    }
                    ModelEdit::RetireEmptyChannel { home, .. }
                    | ModelEdit::RetireUnnamedChannel { home, .. } => {
                        self.channel_ui.retiring.remove(&home.channel);
                    }
                    _ => {}
                }
                let finish = match edit {
                    ModelEdit::RetireEmptyChannel { home, .. }
                    | ModelEdit::RetireUnnamedChannel { home, .. } => {
                        self.finish_channel_reopen(home.channel)
                    }
                    _ => Task::none(),
                };
                let projected = title
                    .and_then(|id| self.absorb_channel_title(id))
                    .unwrap_or_else(|| self.reconcile_after_edge());
                Task::batch(settled.into_iter().chain([result, finish, projected]))
            }
            ModelUpdate::ScopeConflicted {
                identity,
                scope,
                operation,
                change,
                views,
                error,
            } => {
                if identity.is_some_and(|identity| identity != self.workspace_model.identity) {
                    return Task::none();
                }
                let current = views.sequence > self.shared_views.snapshot_sequence;
                self.install_edge_views(views, current);
                self.refuse_conflicting_view_change(scope, operation, change, error)
            }
            ModelUpdate::RestoreCanonicalTitle => self.reconcile_workspace_model(),
            ModelUpdate::RetirementFailed { channel, error } => {
                self.channel_ui.retiring.remove(&channel);
                self.fail_channel_reopen(
                    channel,
                    &format!("Could not reopen the channel: {error}. Try reopening again."),
                );
                Task::none()
            }
            ModelUpdate::RetitleRefused { channel, error } => {
                tracing::warn!(%channel, %error, "the registry refused a change of a channel's name");
                self.status = Some(
                    TransientNotice::warning("Could not change the channel's name")
                        .with_details(error)
                        .answering_request(),
                );
                // A later change still unanswered brings its own row.
                if self.note_channel_retitle_answered(channel) {
                    return Task::none();
                }
                // The registry did not take the name shown here, so the
                // channel goes back to the one it holds.
                self.absorb_channel_title(channel)
                    .unwrap_or_else(Task::none)
            }
            ModelUpdate::TitleDeferred(edit) => {
                self.defer_channel_title_suggestion(&edit);
                Task::none()
            }
            ModelUpdate::SeedRefused {
                scope,
                attempt,
                error,
            } => {
                if !self.refuse_view_seed(scope.clone(), attempt, error.clone()) {
                    return Task::none();
                }
                tracing::warn!(?scope, %error, "the registry refused a view seed");
                self.reconcile_shared_views()
            }
            ModelUpdate::ChannelCreationRefused { channel, error } => {
                self.reject_move_back_channel(channel, error);
                Task::none()
            }
            ModelUpdate::SavedCheckoutRefused {
                channel,
                attempt,
                error,
            } => {
                let scope = crate::workspace_model::views::Scope::Channel(channel);
                let Some(SavedCheckoutWait::Publication {
                    attempt: pending,
                    retry,
                }) = self
                    .shared_views
                    .awaiting_saved_checkouts
                    .get(&scope)
                    .copied()
                else {
                    return Task::none();
                };
                if attempt != pending {
                    return Task::none();
                }
                self.shared_views.awaiting_saved_checkouts.remove(&scope);
                tracing::debug!(%channel, %error, "Deferred publication of a saved channel");
                self.shared_views.refuse_saved_checkout(
                    scope,
                    retry,
                    CheckoutRefusal::Failed {
                        error,
                        present: false,
                    },
                );
                self.reconcile_shared_views()
            }
            ModelUpdate::ViewRefused {
                scope,
                operation,
                error,
            } => {
                tracing::warn!(?scope, %operation, %error, "the registry refused a view edit");
                if self.shared_views.is_requested_transfer(operation) {
                    self.reject_pane_transfer(operation, error);
                } else {
                    let Some((_, _, change)) = self
                        .shared_views
                        .pending
                        .iter()
                        .find(|(id, owner, _)| *id == operation && *owner == scope)
                    else {
                        return Task::none();
                    };
                    use crate::workspace_model::views::Change;
                    let closed =
                        matches!(change, Change::Remove { .. } | Change::RemoveSource { .. })
                            .then(|| change.pane_id());
                    let close_retry = self.capture_worktree_close_retry(&scope, operation, change);
                    let fresh = self.is_pending_fresh_chat_edit(change.pane_id(), operation);
                    let refused_creation = self.refuse_shared_view_edit(&scope, operation, &error);
                    // The error is the registry's own wording, or a resend's
                    // deadline; the trace keeps it, and the person is told
                    // what happened to the pane. A new terminal's own pane
                    // says why it didn't open.
                    if refused_creation {
                        return self.reconcile_shared_views();
                    }
                    let Some(card) = closed else {
                        self.status = Some(TransientNotice::warning(if fresh {
                            error.as_str()
                        } else {
                            super::shared_views::PANE_CHANGE_NOT_SAVED
                        }));
                        return self.reconcile_shared_views();
                    };
                    let projected = self.reconcile_shared_views();
                    self.report_refused_close(&scope, operation, card, close_retry, &error);
                    return projected;
                }
                self.reconcile_shared_views()
            }
            ModelUpdate::ProjectMoveAnswered { refused } => {
                let moves = &mut self.shared_views.project_moves_in_flight;
                *moves = moves.saturating_sub(1);
                if *moves == 0
                    && let Some((sequence, order)) = self.shared_views.deferred_project_order.take()
                    && self
                        .shared_views
                        .metadata_revisions
                        .get(&MetadataKey::ProjectOrder)
                        .is_none_or(|held| *held <= sequence)
                {
                    // A read held back while the move was in flight is newer
                    // than every answer since: its order is the registry's.
                    self.workspace_model.project_order = order;
                    self.order_sidebar_projects();
                }
                if refused {
                    // The registry's order, which the read that follows
                    // brings, is the one to show; an unarranged one lists the
                    // projects by path, as every other window does.
                    Arc::make_mut(&mut self.durable).project_order.clear();
                    self.sidebar_model.apply_project_order(&[]);
                    self.persist();
                }
                Task::none()
            }
            ModelUpdate::NavigationFailed(error) => {
                self.status = Some(
                    TransientNotice::warning("Could not reorder the sidebar")
                        .with_workspace_error(error)
                        .answering_request(),
                );
                Task::none()
            }
            ModelUpdate::Unavailable(error) => {
                self.validate_reopening_chat_proof(None);
                let device_pick = self.fail_device_project_pick(error.clone());
                if self.shared_views.reopening.is_some() {
                    self.set_workspace_reopening(Some(
                        super::shared_views::WorkspaceReopening::Unverified,
                    ));
                    // The writer stays fenced, but the first sends waiting
                    // for this registry have received a definitive refusal.
                    return Task::batch([device_pick, self.refuse_first_sends_without_registry()]);
                }
                tracing::debug!(%error, "this daemon has no shared workspace model");
                self.shared_views.registry_unavailable = true;
                let sends = self.refuse_first_sends_without_registry();
                let attach = self.attach_next_restored_agent();
                let release = self.release_held_terminals();
                // No shared panes are coming for a scope that waited on them.
                let default = self.run_deferred_default_pane();
                Task::batch([
                    attach,
                    release,
                    sends,
                    self.attach_next_restored_agent(),
                    default,
                    device_pick,
                ])
            }
            ModelUpdate::Read(model) => {
                if !self.install_workspace_model_snapshot(model) {
                    return Task::none();
                }
                let closed = self.apply_closed_project_tombstones();
                Task::batch([closed, self.reconcile_workspace_model()])
            }
            ModelUpdate::ReopenFailed {
                reopen,
                registry,
                repository,
                error,
            } => {
                if !registry
                    .is_some_and(|identity| self.workspace_model.observes_registry(identity))
                    || !self.settle_project_reopen(&repository, &reopen)
                {
                    return Task::none();
                }
                self.status = Some(
                    TransientNotice::error("Could not reopen project")
                        .with_workspace_error(error)
                        .answering_request(),
                );
                self.apply_closed_project_tombstones()
            }
            ModelUpdate::DeviceProjectPicked {
                pick,
                registry,
                result,
            } => self.finish_device_project_pick(&pick, registry, result),
            ModelUpdate::Changed { .. } => {
                unreachable!("a changed edge is applied with its own projection")
            }
        }
    }

    fn apply_connected_model(
        &mut self,
        model: WorkspaceModel,
        closed: Vec<CardId>,
        proof: Option<&crate::model::HostSessionProof>,
    ) -> Task<Message> {
        self.validate_reopening_chat_proof(
            proof.filter(|_| self.durable.workspace_model_identity == Some(model.identity)),
        );
        self.shared_views.registry_unavailable = false;
        self.browser_agents.reconnected();
        let old_seed_refusals = self.join_workspace_model(model.identity);
        if !self.workspace_write_held() {
            // Transient seed failures (such as a connection drop during a
            // daemon swap) should retry automatically once reconnected and
            // writable, rather than permanently poisoning the scope.
            self.clear_transient_seed_failures();
        }
        self.install_workspace_model_snapshot(model);
        let device_pick = self.check_device_project_pick_registry();
        self.shared_views.closed.extend(closed);
        let opened = self.rebind_published_project_reopens();
        let closed = self.apply_closed_project_tombstones();
        // Let the verified snapshot admit matching scopes before saving and
        // offering seeds. Publishing first would seed even an authoritative
        // empty view and strand its selected default behind that receipt.
        let reconciled = self.reconcile_workspace_model_in(None, None, opened);
        if let Some(old_seed_refusals) = old_seed_refusals {
            // Reconciliation offered unsettled seeds once against the new
            // registry. Keep the previous notice only where a definitive
            // refusal still needs admitting, and keep any newer refusal that
            // already won.
            for (scope, error) in old_seed_refusals {
                if !super::shared_views::seed_refusal::is_transient_seed_failure(&error)
                    && !self.shared_views.scope_settled(&scope)
                {
                    self.shared_views
                        .seed_failures
                        .entry(scope)
                        .or_insert(error);
                }
            }
        }
        Task::batch([closed, reconciled, device_pick])
    }

    /// Installs one observed change and projects it once. A publishing window
    /// uses the same installation before acknowledging its pending operation,
    /// then performs its one projection after that overlay has been removed.
    ///
    /// Also returns what is left to project: an edge that changed nothing
    /// leaves the window as the last reconciliation and projection made it,
    /// so it skips both, unless the window holds work only a complete
    /// reconciliation finishes.
    fn apply_changed_edge(
        &mut self,
        sequence: u64,
        edit: &ModelEdit,
        changes: EdgeChanges,
    ) -> (Task<Message>, Projection) {
        let title = channel_title_only(edit, &changes.effects, &changes.views);
        let mut phase = WorkspaceProjectionTiming::new(true);
        let Some(Installed {
            task: installed,
            changed,
        }) = self.install_edge(sequence, edit, changes, true)
        else {
            return (Task::none(), Projection::Unchanged);
        };
        phase.mark("edge_install");
        if !changed {
            // An echo of an edge this window already installed, such as the
            // observer's copy of its own receipt, or an edge older than every
            // row it names.
            match self.reconciliation_owed() {
                Some(reason) => {
                    tracing::trace!(target: "cagents::workspace_projection", selected = false, reason, "Reconciling an edge that changed nothing");
                }
                None => {
                    tracing::trace!(target: "cagents::workspace_projection", selected = true, "Skipped an edge that changed nothing");
                    // In a run that already owes a reconciliation, the window
                    // is not yet reconciled to compare against. The check
                    // leaves out the naming stage, which runs next either way.
                    #[cfg(test)]
                    if !self.observed_run.is_some_and(|owed| owed.reconcile) {
                        super::reconcile_oracle::check_skipped(self, edit_kind(edit));
                    }
                    // A runtime attached since the last reconciliation can
                    // make a channel name suggestion, which that
                    // reconciliation's naming stage would have sampled. A
                    // name it writes reaches the pane headers and the window
                    // title, as a presentation edge's does.
                    let naming_source = Arc::downgrade(&self.durable);
                    let naming = self.refresh_channel_naming();
                    let projection = if naming_source.as_ptr() == Arc::as_ptr(&self.durable) {
                        Projection::Unchanged
                    } else {
                        Projection::Chrome
                    };
                    return (Task::batch([installed, naming]), projection);
                }
            }
        }
        if let Some(id) = title
            && let Some(title) = self.absorb_channel_title(id)
        {
            return (Task::batch([installed, title]), Projection::Full);
        }
        (
            Task::batch([installed, self.reconcile_after_edge()]),
            Projection::Full,
        )
    }

    /// Work this window holds that only a complete reconciliation finishes,
    /// so an edge must not skip it even when the edge changed nothing.
    ///
    /// Some of it can stay held for a long time, such as a deletion whose
    /// registry request failed or a local conversation still waiting to
    /// publish; every edge until it settles then reconciles, as before edges
    /// could skip, and the trace gives the reason.
    fn reconciliation_owed(&mut self) -> Option<&'static str> {
        if !self.pending_repository_reconciliation.is_empty() {
            Some("a repository reconciliation is deferred")
        } else if self.holds_unpublished_local_chat() {
            Some("an unpublished local conversation needs reconciliation")
        } else if self.holds_unqueued_creation() {
            Some("a new terminal's Insert wasn't queued")
        } else if self.channel_title_suggestion_pending() {
            Some("a channel name suggestion is waiting")
        } else if self.channel_ui.deletion_unsettled() {
            Some("a channel deletion is unsettled")
        } else if self.shared_views.reconciled_topology != self.view_topology_revision() {
            Some("the worktree topology changed")
        } else {
            None
        }
    }

    fn install_changed_edge(
        &mut self,
        sequence: u64,
        edit: &ModelEdit,
        changes: EdgeChanges,
    ) -> Option<Task<Message>> {
        self.install_edge(sequence, edit, changes, false)
            .map(|installed| installed.task)
    }

    /// Installs canonical rows and scope authority, preserving lifecycle tasks
    /// without projecting the workspace or advancing a complete-model watermark.
    ///
    /// `None` for another registry's edge. Otherwise it reports whether the
    /// edge changed anything a reconciliation reads: a view, a closed pane, a
    /// canonical row, or this window's own lifecycle state.
    fn install_edge(
        &mut self,
        sequence: u64,
        edit: &ModelEdit,
        changes: EdgeChanges,
        observed: bool,
    ) -> Option<Installed> {
        if changes
            .identity
            .is_some_and(|identity| identity != self.workspace_model.identity)
        {
            return None;
        }
        // Retiring a removed channel's cards or closing a removed project
        // walks the window's channels, which in a run hold only the edges
        // reconciled so far: a pane an earlier edge moved out would still
        // read as the channel's own, and be torn down with it.
        let mut tasks = Vec::new();
        if !changes.effects.removed_channels.is_empty()
            || !changes.effects.removed_projects.is_empty()
        {
            self.settle_observed_run(&mut tasks);
        }
        // Each of these edits settles a lifecycle intent that the
        // reconciliation completes, whatever rows it carries.
        let settles_lifecycle = matches!(
            edit,
            ModelEdit::DeleteChannel { .. }
                | ModelEdit::CloseProject { .. }
                | ModelEdit::CloseConfirmedProject { .. }
                | ModelEdit::RetireEmptyChannel { .. }
                | ModelEdit::RetireUnnamedChannel { .. }
                | ModelEdit::RetiredChannelWorkChanged
        );
        let closed = self.shared_views.closed.len();
        if sequence >= self.shared_views.snapshot_sequence {
            self.observe_terminal_retirement(sequence, edit, &changes);
        }
        self.shared_views
            .closed
            .extend(changes.effects.closed.iter().copied());
        let mut changed = self.install_edge_views(
            changes.views,
            sequence > self.shared_views.snapshot_sequence,
        ) | (self.shared_views.closed.len() != closed)
            | settles_lifecycle;
        if changed && self.observed_run.is_some() {
            // A later edge in this run may restore the same descriptor after
            // a transfer or replacement that revoked the original attachment.
            self.validate_reopening_chat_panes();
            self.validate_deferred_pane_resumes();
        }
        if sequence < self.shared_views.snapshot_sequence {
            // A later snapshot can show the absence without telling us that
            // another window explicitly deleted this channel. That proof
            // revokes an automatic revival, unless the channel is live again.
            // A publisher receipt can instead confirm this window's own
            // no-op deletion after empty-channel retirement.
            let tombstone = match *edit {
                ModelEdit::DeleteChannel { id } if observed => Some(id),
                ModelEdit::CreateChannel { id, .. } => Some(id),
                _ => None,
            };
            if let Some(id) = tombstone
                && changes.effects.removed_channels.contains(&id)
                && self.workspace_model.channel(id).is_none()
                && self
                    .workspace_model
                    .views
                    .iter()
                    .all(|view| view.scope != crate::workspace_model::views::Scope::Channel(id))
            {
                tasks.push(self.settle_removed_channel(edit, id));
            }
            if let ModelEdit::CloseProject { repository }
            | ModelEdit::CloseConfirmedProject { repository, .. } = edit
            {
                let removed: Vec<_> = changes
                    .effects
                    .removed_channels
                    .into_iter()
                    .filter(|id| self.workspace_model.channel(*id).is_none())
                    .collect();
                if self.workspace_model.closed_projects.contains(repository) {
                    tasks.push(self.close_shared_project(repository, &removed));
                }
                for id in removed {
                    tasks.push(self.settle_removed_channel(edit, id));
                }
            }
            return Some(Installed {
                task: settled_tasks(tasks),
                changed,
            });
        }
        let floor = self.shared_views.snapshot_sequence;
        let (protected_channels, protected_projects) =
            if changes.effects.removed_projects.is_empty()
                && changes.effects.removed_channels.is_empty()
            {
                (HashSet::new(), HashSet::new())
            } else {
                self.newer_live_ancestors(sequence)
            };
        let execution_edge = observed && matches!(edit, ModelEdit::AgentsChanged);
        let stale_automation_edge =
            execution_edge && sequence < self.shared_views.automation_agent_floor;
        let revisions = &mut self.shared_views.metadata_revisions;
        let mut accepts = |key| {
            let held = revisions.entry(key).or_insert(floor);
            if sequence < *held {
                false
            } else {
                *held = sequence;
                true
            }
        };
        // View changes are installed separately, above. Updating the rows
        // and sequence below does not invalidate a view publication.
        let model = &mut self.workspace_model.model;
        let effects = changes.effects;
        let mut reopened_projects = Vec::new();
        let mut closed_projects = Vec::new();
        let mut removed_channels = Vec::new();
        for project in effects.projects {
            if !accepts(MetadataKey::Project(project.repository.clone())) {
                continue;
            }
            let reopened = model.closed_projects.len();
            model
                .closed_projects
                .retain(|path| path != &project.repository);
            if model.closed_projects.len() != reopened {
                reopened_projects.push(project.repository.clone());
                changed = true;
            }
            match model
                .projects
                .iter_mut()
                .find(|held| held.repository == project.repository)
            {
                Some(held) if *held == project => {}
                Some(held) => {
                    *held = project;
                    changed = true;
                }
                None => {
                    model.projects.push(project);
                    changed = true;
                }
            }
        }
        for repository in effects.removed_projects {
            // Closing a project also deletes its order. Record that tombstone
            // even if a later reopen or live child already protects the parent.
            if accepts(MetadataKey::Navigation(repository.clone())) {
                let held = model.navigation_orders.len();
                model
                    .navigation_orders
                    .retain(|held| held.repository != repository);
                changed |= model.navigation_orders.len() != held;
            }
            // Closing a project also drops it from the project order.
            if model.project_order.contains(&repository) && accepts(MetadataKey::ProjectOrder) {
                model.project_order.retain(|held| *held != repository);
                changed = true;
            }
            if protected_projects.contains(&repository)
                || !accepts(MetadataKey::Project(repository.clone()))
            {
                continue;
            }
            model.projects.retain(|held| held.repository != repository);
            if !model.closed_projects.contains(&repository) {
                model.closed_projects.push(repository.clone());
            }
            changed = true;
            closed_projects.push(repository);
        }
        for channel in effects.channels {
            if !accepts(MetadataKey::Channel(channel.id)) {
                continue;
            }
            match model.channels.iter_mut().find(|held| held.id == channel.id) {
                Some(held) if *held == channel => {}
                Some(held) => {
                    *held = channel;
                    changed = true;
                }
                None => {
                    model.channels.push(channel);
                    changed = true;
                }
            }
        }
        for id in effects.removed_channels {
            if protected_channels.contains(&id) || !accepts(MetadataKey::Channel(id)) {
                continue;
            }
            model.channels.retain(|held| held.id != id);
            changed = true;
            removed_channels.push(id);
        }
        for order in effects.navigation_orders {
            if !accepts(MetadataKey::Navigation(order.repository.clone())) {
                continue;
            }
            let held = model
                .navigation_orders
                .iter()
                .find(|held| held.repository == order.repository);
            if held.map_or(order.items.is_empty(), |held| *held == order) {
                continue;
            }
            model
                .navigation_orders
                .retain(|held| held.repository != order.repository);
            if !order.items.is_empty() {
                model.navigation_orders.push(order);
            }
            changed = true;
        }
        if let Some(order) = effects.project_order
            && accepts(MetadataKey::ProjectOrder)
            && model.project_order != order
        {
            model.project_order = order;
            changed = true;
        }
        if let Some(browsers) = effects.browser_agents
            && accepts(MetadataKey::BrowserAgents)
            && model.browser_agents != browsers
        {
            model.browser_agents = browsers;
            changed = true;
        }
        let mut restored_agents = Vec::new();
        let mut removed_agents = Vec::new();
        let mut withdrawn_agents = Vec::new();
        for agent in effects.agents {
            if (stale_automation_edge && automation_agent(&agent))
                || !accepts(MetadataKey::Agent(agent.id))
            {
                continue;
            }
            restored_agents.push(agent.id);
            self.shared_views
                .automation_interaction
                .observe_agent(&agent);
            match model.agents.iter_mut().find(|held| held.id == agent.id) {
                Some(held) if *held == agent => {}
                Some(held) => {
                    *held = agent;
                    changed = true;
                }
                None => {
                    model.agents.push(agent);
                    changed = true;
                }
            }
        }
        for id in effects.removed_agents {
            if (stale_automation_edge && !model.agents.iter().any(|agent| agent.id == id))
                || !accepts(MetadataKey::Agent(id))
            {
                continue;
            }
            removed_agents.push(id);
            if let Some(index) = model.agents.iter().position(|held| held.id == id) {
                withdrawn_agents.push(model.agents.remove(index));
                changed = true;
            }
        }
        model.sequence = model.sequence.max(sequence);
        for id in restored_agents {
            self.forget_withdrawn_automation_agent(id);
        }
        for id in &removed_agents {
            self.forget_agent_presentation(*id);
        }
        for agent in withdrawn_agents {
            if execution_edge && automation_agent(&agent) {
                // The execution connection publishes its own edges in order.
                // Its floor replaces the clock of an automation it withdrew,
                // without rejecting unrelated receipts from the model writer.
                self.shared_views.automation_agent_floor =
                    self.shared_views.automation_agent_floor.max(sequence);
                self.shared_views
                    .metadata_revisions
                    .remove(&MetadataKey::Agent(agent.id));
            }
            self.remember_withdrawn_automation_agent(agent);
        }
        if let ModelEdit::SeedView { scope, panes, .. } = edit {
            changed |= self.withdraw_seeded_automation_panes(scope, panes, &removed_agents);
        }
        for repository in reopened_projects {
            self.observe_project_reopened(&repository);
        }
        for repository in closed_projects {
            tasks.push(self.close_shared_project(&repository, &removed_channels));
        }
        for id in removed_channels {
            tasks.push(self.settle_removed_channel(edit, id));
        }
        if let ModelEdit::ReopenProject { repository, .. } = edit
            && self.workspace_model.project(repository).is_some()
        {
            self.cancel_shared_project_close(repository);
            self.project_ui.closed.remove(repository);
            changed = true;
        }
        Some(Installed {
            task: Task::batch(tasks),
            changed,
        })
    }

    fn observe_terminal_retirement(
        &mut self,
        sequence: u64,
        edit: &ModelEdit,
        changes: &EdgeChanges,
    ) {
        use crate::workspace_model::views::{Change, same_removal_source};
        if changes.identity != Some(self.workspace_model.identity) {
            return;
        }
        // The publisher's receipt and the observer can deliver the same
        // close. Only a subsequent close can invalidate the known witness.
        for card in &changes.effects.closed {
            if let std::collections::hash_map::Entry::Occupied(known) =
                self.shared_views.terminal_retirements.entry(*card)
                && known.get().sequence < sequence
            {
                known.remove();
            }
        }
        let ModelEdit::ChangeView {
            scope,
            change:
                Change::RemoveSource {
                    registry,
                    before,
                    capture: Some(capture),
                    ..
                },
            ..
        } = edit
        else {
            return;
        };
        let CardKind::Terminal(terminal) = &before.kind else {
            return;
        };
        if changes.identity != Some(*registry)
            || *registry == crate::workspace_model::NO_REGISTRY
            || capture.registry != *registry
            || &capture.scope != scope
            || !same_removal_source(&capture.before, before)
            || !changes.effects.closed.contains(&before.id)
            || self
                .shared_views
                .view_sequences
                .get(scope)
                .is_some_and(|known| *known > sequence)
            || self
                .shared_views
                .scope_absences
                .get(scope)
                .is_some_and(|known| *known > sequence)
        {
            return;
        }
        if self.card_state(before.id).is_some_and(|card| {
            matches!(&card.kind, CardKind::Terminal(source) if source.continuity.live_proof().is_some())
                && same_removal_source(before, &crate::workspace_model::views::Pane {
                    kind: card.kind.clone(),
                    ..before.clone()
                })
        }) {
            self.shared_views
                .terminal_retirements
                .entry(before.id)
                .or_insert(super::shared_views::TerminalRetirement {
                    terminal: terminal.id,
                    sequence,
                });
        }
    }

    fn settle_removed_channel(&mut self, edit: &ModelEdit, id: ChannelId) -> Task<Message> {
        self.reject_move_back_channel(
            id,
            "The destination channel was removed before the move could start".into(),
        );
        if !matches!(
            edit,
            ModelEdit::RetireEmptyChannel { .. } | ModelEdit::RetireUnnamedChannel { .. }
        ) {
            self.forget_channel_revival(id);
        }
        let registered_close = matches!(
            edit,
            ModelEdit::CloseProject { .. }
                | ModelEdit::CloseConfirmedProject { .. }
                | ModelEdit::CreateChannel { .. }
        );
        if (registered_close || matches!(edit, ModelEdit::DeleteChannel { .. }))
            && let Some(index) = self
                .durable
                .channels
                .iter()
                .position(|channel| channel.id == id && !channel.shared)
        {
            // An unacknowledged creation was shared if the registry deleted it.
            Arc::make_mut(&mut self.durable).channels[index].shared = true;
            if registered_close {
                // A late close edge or the tombstone returned by a replayed
                // creation can be the first proof that the registry removed
                // this channel. Run its checked session cleanup.
                return self.delete_project_channels(vec![id]);
            }
        }
        Task::batch([
            self.retire_registry_removed_channel(id),
            self.finish_channel_reopen(id),
        ])
    }

    /// Installs complete views by revision. A missing scope requires a current
    /// edge or its own scoped read taken after the complete snapshot.
    pub(super) fn install_edge_views(&mut self, changes: ViewChanges, current: bool) -> bool {
        let shared_views = &mut self.shared_views;
        let retirements = &mut shared_views.terminal_retirements;
        let changed = crate::workspace_model::registry_copy::install_view_changes(
            &mut self.workspace_model.model.views,
            crate::workspace_model::registry_copy::ScopeFences {
                floor: shared_views.snapshot_sequence,
                view_sequences: &mut shared_views.view_sequences,
                scope_absences: &mut shared_views.scope_absences,
            },
            changes,
            current,
            |view| {
                for pane in &view.panes {
                    retirements.remove(&pane.id);
                }
            },
        );
        if changed {
            self.workspace_model.views_revision = crate::revision::next_revision();
        }
        changed
    }

    /// Shows a channel's new name from an already folded title edge.
    ///
    /// A name changes no project, channel membership, view or agent, which
    /// are everything [`Self::reconcile_workspace_model`] projects, so only
    /// the channel itself is absorbed rather than every view the window
    /// holds. Its save waits like a navigation save: the registry already
    /// holds the name, and a burst of renames is saved once. Nor does that
    /// save project views, since none of them reads a name.
    ///
    /// `None` leaves a channel this window does not show as an ordinary
    /// member, such as one it has yet to adopt or is deleting, to the full
    /// reconciliation.
    fn absorb_channel_title(&mut self, id: ChannelId) -> Option<Task<Message>> {
        if self.channel_ui.is_deleting(id) || self.channel_ui.was_deleted(id) {
            return None;
        }
        let index = self
            .durable
            .channels
            .iter()
            .position(|local| local.id == id)?;
        let shared = self.workspace_model.channel(id)?.clone();
        let mut tasks = Vec::new();
        if self.absorb_shared_channel(index, &shared) {
            self.sort_durable_channels();
            self.refresh_sidebar_channels();
            tasks.push(self.sync_chrome());
            tasks.push(self.save_snapshot_soon());
        }
        // A manual name ends a pending suggestion, and a name arriving can
        // release one this window was holding back.
        tasks.push(self.refresh_channel_naming());
        Some(Task::batch(tasks))
    }

    pub(super) fn apply_closed_project_tombstones(&mut self) -> Task<Message> {
        let closed = self
            .workspace_model
            .closed_projects
            .iter()
            .filter(|repository| {
                !self.project_ui.closed.contains(*repository)
                    && !self.project_ui.is_reopening(repository)
            })
            .cloned()
            .collect::<Vec<_>>();
        Task::batch(
            closed
                .into_iter()
                .map(|repository| self.close_shared_project(&repository, &[])),
        )
    }

    /// Settles what this window has shared with the registry it just reached.
    ///
    /// A [`ProjectChannel::shared`] flag only means anything relative to the
    /// registry it was set against, so an identity this window has not recorded
    /// means it has shared nothing at all: with a replaced daemon or a wiped
    /// data directory, every flag is a claim about a registry that no longer
    /// exists. Clearing them is what keeps the next reconciliation from reading
    /// a fresh registry's silence as a deletion and tombstoning the cards in
    /// every channel the user has.
    ///
    /// Nor has this window told that registry which projects it has open: the
    /// next complete reconciliation does (see [`Self::introduce_open_projects`]).
    fn join_workspace_model(
        &mut self,
        identity: uuid::Uuid,
    ) -> Option<HashMap<crate::workspace_model::views::Scope, String>> {
        if self.durable.workspace_model_identity == Some(identity) {
            return None;
        }
        self.materialize_replica_snapshot();
        let failed_seeds = std::mem::take(&mut self.shared_views.seed_failures);
        // A pending automatic composer is a window navigation intent, not
        // authority from the old registry. The new scope must initialize
        // before that exact still-selected intent can open anything.
        let deferred_default = self.shared_views.deferred_default.take();
        self.clear_retained_editor_changes();
        self.clear_worktree_close_notices();
        self.shared_views = super::shared_views::State::for_workspace(&self.durable);
        self.shared_views.deferred_default = deferred_default;
        self.clear_closed_chat_drafts();
        let durable = Arc::make_mut(&mut self.durable);
        durable.workspace_model_identity = Some(identity);
        for channel in durable.channels.iter_mut() {
            channel.shared = false;
        }
        self.shared_views.unintroduced_projects = true;
        Some(failed_seeds)
    }

    /// Mirrors the cached shared model into this window's own store.
    ///
    /// A channel the registry lacks is decided by whether this window recorded
    /// having shared it. Never shared means new to the registry, so it is
    /// published; shared means it was deleted somewhere else, so it retires.
    /// The distinction is the whole join rule: before a window has shared a
    /// channel, the registry's silence about that channel carries no
    /// information, and retiring on it would tombstone the cards inside a
    /// channel nobody deleted.
    ///
    /// The first window to reach an empty registry therefore publishes
    /// everything it has, because nothing is flagged - the migration for a
    /// workspace that predates the registry, arrived at by the general rule
    /// rather than by a request of its own.
    ///
    /// Nothing happens at all until a registry has answered. The window
    /// reconciles on its own events too - a repository finishing loading is one -
    /// and the cached model starts out as a [`WorkspaceModel::default`], whose
    /// emptiness is not a registry's emptiness. Publishing against it would be
    /// premature and retiring against it would be destruction.
    pub(super) fn reconcile_workspace_model(&mut self) -> Task<Message> {
        self.reconcile_workspace_model_in(None, None, HashSet::new())
    }

    pub(super) fn reconcile_workspace_model_for_repository(
        &mut self,
        repository: &Path,
    ) -> Task<Message> {
        self.reconcile_workspace_model_in(Some(&[repository]), None, HashSet::new())
    }

    pub(super) fn retry_saved_checkout_sharing(&mut self, id: ChannelId) -> Task<Message> {
        if !self.checkout_sharing_refused(id) {
            return Task::none();
        }
        let Some(project) = self
            .durable
            .channels
            .iter()
            .find(|channel| channel.id == id)
            .and_then(|channel| self.sidebar_model.project(channel.project_id))
        else {
            return Task::none();
        };
        let repository = project.repository.clone();
        self.reconcile_workspace_model_in(Some(&[&repository]), Some(id), HashSet::new())
    }

    /// Defers a background repository load's reconciliation, so a run of
    /// loads, such as every project restored at startup, reconciles and saves
    /// once rather than once per project. The deferred pass is the one each
    /// load would have run, over all of them together. It runs on
    /// [`Message::RepositoryReconciliationDue`], or before the window handles
    /// any message other than another background load. Until then a frame may
    /// draw a loaded project before the channels and panes the shared model
    /// holds for it, which the deferred pass then adds.
    ///
    /// Without a registry there is nothing to reconcile against, as in
    /// [`Self::reconcile_workspace_model`]; connecting to one reconciles
    /// everything.
    pub(super) fn defer_repository_reconciliation(&mut self, repository: PathBuf) -> Task<Message> {
        if self.workspace_model.identity == NO_REGISTRY {
            return Task::none();
        }
        let armed = !self.pending_repository_reconciliation.is_empty();
        if !self.pending_repository_reconciliation.contains(&repository) {
            self.pending_repository_reconciliation.push(repository);
        }
        if armed {
            Task::none()
        } else {
            cosmic::task::message(Message::RepositoryReconciliationDue)
        }
    }

    /// Runs the reconciliation [`Self::defer_repository_reconciliation`]
    /// deferred, if no complete one has run since.
    pub(super) fn reconcile_pending_repositories(&mut self) -> Task<Message> {
        let pending = std::mem::take(&mut self.pending_repository_reconciliation);
        if pending.is_empty() {
            return Task::none();
        }
        tracing::debug!(target: "cagents::workspace_pipeline", stage = "repository_reconciliation",
            repositories = pending.len(), "Reconciled repository loads together");
        let repositories = pending.iter().map(PathBuf::as_path).collect::<Vec<_>>();
        self.reconcile_workspace_model_in(Some(&repositories), None, HashSet::new())
    }

    pub(super) fn reconcile_workspace_model_in(
        &mut self,
        repositories: Option<&[&Path]>,
        checkout_retry: Option<ChannelId>,
        mut opened: HashSet<PathBuf>,
    ) -> Task<Message> {
        if repositories.is_none() {
            // A complete pass covers every scope a deferred one would select,
            // and everything a run of model updates has owed so far.
            self.pending_repository_reconciliation.clear();
            if let Some(owed) = &mut self.observed_run {
                owed.reconcile = false;
            }
        }
        if self.workspace_model.identity == NO_REGISTRY {
            return Task::none();
        }
        // Only a complete pass is timed: it is the one every structural edge
        // pays, and its stages split the reconciliation's own walks from the
        // shared views' projection.
        #[cfg(test)]
        if repositories.is_none() && !super::reconcile_oracle::verifying() {
            COMPLETE_RECONCILIATIONS.with(|count| count.set(count.get() + 1));
        }
        let mut phase = WorkspaceProjectionTiming::new(repositories.is_none());
        // Taken rather than cloned: reconciling needs `&mut self` for the
        // window's own store, and the model is put back untouched.
        let model = std::mem::take(&mut self.workspace_model);
        self.reconcile_shared_checkout_state(&model);
        let mut tasks = Vec::new();
        let mut changed = false;
        // Projects first, so a channel's owner exists by the time the channel is
        // considered.
        for shared in &model.projects {
            if self.project_ui.closed.contains(&shared.repository) {
                continue;
            }
            match self.adopt_shared_project(shared) {
                Adoption::Applied => changed = true,
                Adoption::Opening(task) => tasks.push(task),
                Adoption::Retained => {}
            }
        }
        if let Some(restored) = self.restore_parked_project_channels(&model) {
            changed = true;
            tasks.push(restored);
        }
        phase.mark("reconcile_projects");
        // Written only where an order changed, so an unchanged sidebar keeps
        // its revision and the navigation list its cache.
        let navigation_order = |project: &SidebarProject| {
            model
                .navigation_orders
                .iter()
                .find(|order| order.repository == project.repository)
                .map_or(&[][..], |order| order.items.as_slice())
        };
        if self
            .sidebar_model
            .projects
            .iter()
            .any(|project| project.navigation_order != navigation_order(project))
        {
            for project in &mut self.sidebar_model.projects {
                let order = navigation_order(project);
                if project.navigation_order != order {
                    project.navigation_order = order.to_vec();
                }
            }
        }
        for shared in &model.channels {
            if self.channel_ui.is_deleting(shared.id) || self.channel_ui.was_deleted(shared.id) {
                continue;
            }
            match self
                .durable
                .channels
                .iter()
                .position(|local| local.id == shared.id)
            {
                Some(index) => {
                    if self.absorb_shared_channel(index, shared) {
                        changed = true;
                    }
                }
                None => {
                    match self.adopt_shared_channel(shared, model.project(&shared.repository)) {
                        Adoption::Applied => changed = true,
                        Adoption::Opening(task) => tasks.push(task),
                        Adoption::Retained => {}
                    }
                }
            }
        }
        phase.mark("reconcile_channels");
        let mut republished = Vec::new();
        let retired = channels_absent_from_model(&self.durable.channels, &model.channels);
        for (id, shared) in retired {
            if self.keeps_registry_removed_channel(id) {
                continue;
            }
            if shared {
                // The window's own deletion path, so a channel that disappeared
                // elsewhere retires its cards exactly as a local delete retires
                // them.
                let withdrawn = self.withdrawn_channel_automation_panes(id, &model);
                self.detach_withdrawn_channel_automation_panes(id, &withdrawn);
                tasks.push(self.retire_peer_channel(id));
                changed = true;
            } else {
                republished.push(id);
            }
        }
        // Published in ascending local rank, so channels this window is
        // introducing keep their relative order under the fresh ranks the
        // registry assigns them. Those ranks are higher than everything the
        // registry already held, so a rejoining window's channels sort above
        // channels that may be older in wall-clock terms: a rank is the order
        // the registry learned of a channel, not the order a user made one, and
        // that is the only order two windows can agree on without a clock they
        // share.
        // Each project is opened at most once in a pass, before its channels.
        if !self.shared_views.awaiting_saved_checkouts.is_empty()
            || !self.shared_views.refused_saved_checkouts.is_empty()
        {
            let absent = republished.iter().copied().collect::<HashSet<_>>();
            let still_unshared = |scope: &crate::workspace_model::views::Scope| matches!(scope, crate::workspace_model::views::Scope::Channel(id) if absent.contains(id));
            self.shared_views
                .awaiting_saved_checkouts
                .retain(|scope, _| still_unshared(scope));
            self.shared_views
                .refused_saved_checkouts
                .retain(|scope, _| still_unshared(scope));
            self.shared_views
                .saved_checkout_retry_failures
                .retain(still_unshared);
            let refused = &self.shared_views.refused_saved_checkouts;
            self.channel_ui.checkout_details_open.retain(|id| {
                matches!(
                    refused.get(&crate::workspace_model::views::Scope::Channel(*id)),
                    Some(CheckoutRefusal::Failed { .. })
                )
            });
        }
        if !self.workspace_write_held() {
            if repositories.is_none()
                && std::mem::take(&mut self.shared_views.unintroduced_projects)
            {
                self.introduce_open_projects(&model, &mut opened);
            }
            for id in republished {
                self.publish_shared_channel(
                    id,
                    &model,
                    &mut opened,
                    repositories,
                    checkout_retry == Some(id),
                );
            }
        }
        phase.mark("reconcile_publish");
        // Admission uses this incoming snapshot, not fences left by a previous
        // projection. A stale sibling pane is fenced by itself: it must not
        // defer an unrelated fresh actor's admission to the same scope.
        let display_index = crate::workspace_model::views::ManagedDisplayIndex::new(&model);
        self.shared_views.reset_blocked_scopes();
        self.shared_views.quarantined =
            super::shared_views::quarantined_managed_panes(&model, &model.views, &display_index);
        let mut new_managed_panes = Vec::new();
        let mut adopted_scopes = HashSet::new();
        let local_channels =
            (!model.agents.is_empty()).then(|| ManagedChannels::new(&self.durable.channels));
        self.card_indices.rebuild(&self.durable.cards);
        for agent in &model.agents {
            let id = CardId::from_uuid(agent.id.as_uuid());
            // A fenced pane's saved session is not the one its agent runs, so
            // no card is created, attached or moved for it from that session.
            if self.shared_views.closed.contains(&id) || self.shared_views.quarantined.contains(&id)
            {
                continue;
            }
            if let Some(display) = display_index.resolve(agent) {
                // The daemon grants automatic visibility through the exact
                // canonical pane it published. Without it, opening the agent
                // still requires a history or notification action.
                if display.pane.is_none()
                    && matches!(
                        agent.origin,
                        crate::agent_execution::Origin::Automation { .. }
                    )
                {
                    continue;
                }
                let card = CardId::from_uuid(agent.id.as_uuid());
                let unpublished = display.pane.is_none() && self.card_state(card).is_none();
                if unpublished && self.workspace_write_held() {
                    continue;
                }
                let scope = display.scope.clone();
                if let Some(task) = self.adopt_execution_agent_display_with_channels(
                    agent,
                    display,
                    local_channels.as_ref(),
                ) {
                    adopted_scopes.insert(scope.clone());
                    if unpublished {
                        new_managed_panes.push((scope, card));
                    }
                    changed = true;
                    tasks.push(task);
                }
            }
        }
        self.workspace_model = model;
        // An unarranged sidebar is already in this window's own order.
        if !self.workspace_model.project_order.is_empty() {
            changed |= self.order_sidebar_projects();
        }
        self.seed_project_order();
        // First adoption has no authoritative pane to project yet. Publish only
        // these exact new descriptors and overlay their pending Inserts before
        // passive projection; existing panes still project before persistence.
        for (scope, card) in new_managed_panes {
            self.publish_new_managed_pane(scope, card);
        }
        // Normalize only sidebar ranks before the existing projection writes
        // its snapshot. The source/operation barriers and pending Inserts above
        // stay in place; no pane or canonical view metadata is changed here.
        if changed {
            self.sort_durable_channels();
        }
        phase.mark("reconcile_agents");
        // Fence canonical evidence and finish projecting authoritative pane
        // sources before reconciliation persists. Publishing earlier would mix
        // old descriptors with newly received pending-start flags.
        tasks.push(match repositories {
            Some(repositories) => {
                self.reconcile_shared_views_for_repositories(repositories, &adopted_scopes)
            }
            None => self.reconcile_shared_views(),
        });
        phase.mark("reconcile_shared_views");
        // A channel marked internal since the sidebar was drawn changes no
        // channel the window keeps, but its row and selection must go.
        changed |= self.shows_internal_channel();
        if changed {
            self.refresh_sidebar_channels();
            tasks.push(self.leave_internal_channel());
            tasks.push(self.sync_chrome());
        }
        // The reconcile oracle compares everything before this stage, which a
        // skipped edge runs as well.
        #[cfg(test)]
        let naming = !super::reconcile_oracle::verifying();
        #[cfg(not(test))]
        let naming = true;
        if naming {
            tasks.push(self.refresh_channel_naming());
        }
        phase.mark("reconcile_naming");
        if repositories.is_none() {
            // Read after the pass, which can adopt projects and worktrees.
            self.shared_views.reconciled_topology = self.view_topology_revision();
        }
        Task::batch(tasks)
    }

    fn restore_parked_project_channels(&mut self, model: &WorkspaceModel) -> Option<Task<Message>> {
        if self.project_ui.parked_channels.is_empty() {
            return None;
        }
        let registered: HashSet<_> = model
            .projects
            .iter()
            .map(|project| project.repository.as_path())
            .collect();
        let reopened: HashMap<_, _> = self
            .sidebar_model
            .projects
            .iter()
            .filter(|project| registered.contains(project.repository.as_path()))
            .map(|project| (project.repository.as_path(), project.id))
            .collect();
        let mut changed = false;
        let mut remaining = HashSet::new();
        let mut cards = Vec::new();
        for channel in &mut Arc::make_mut(&mut self.durable).channels {
            let previous = channel.project_id;
            let Some(repository) = self.project_ui.parked_channels.get(&previous) else {
                continue;
            };
            if let Some(&project) = reopened.get(repository.as_path())
                && !self.channel_ui.is_deleting(channel.id)
            {
                channel.project_id = project;
                changed = true;
                cards.extend(channel.cards.iter().map(|&card| (card, previous, project)));
            } else {
                remaining.insert(previous);
            }
        }
        self.project_ui
            .parked_channels
            .retain(|id, _| remaining.contains(id));
        if !changed {
            return None;
        }
        let mut tasks = Vec::new();
        for (card, previous, project) in cards {
            let Some(CardState {
                kind: CardKind::Repository(view),
                existence: Existence::Open,
                ..
            }) = self.card_state_mut(card)
            else {
                continue;
            };
            if view.project != previous {
                continue;
            }
            view.project = project;
            let view = view.clone();
            if let Some(navigation) = Arc::make_mut(&mut self.durable)
                .repository_navigation
                .get_mut(&card)
                && navigation.project == previous
            {
                navigation.project = project;
            }
            if let Some(navigation) = self.released_repository_navigation.get_mut(&card)
                && navigation.project == previous
            {
                navigation.project = project;
            }
            if let Some(CardRuntime::Repository(runtime)) = self.cards.get_mut(&card) {
                // Keep the editor already attached here, including its buffer.
                runtime.descriptor.project = project;
            } else {
                tasks.push(self.attach_repository_pane(card, view));
            }
        }
        tasks.push(self.save_snapshot_soon());
        Some(Task::batch(tasks))
    }

    /// Adoption records the daemon's exact descriptor without launching a
    /// replacement, switching channels, or taking focus from current work.
    pub(super) fn adopt_execution_agent(
        &mut self,
        agent: &crate::agent_execution::Agent,
    ) -> Option<Task<Message>> {
        let display = crate::workspace_model::views::managed_display(&self.workspace_model, agent)?;
        self.adopt_execution_agent_display(agent, display)
    }

    pub(super) fn adopt_execution_agent_display(
        &mut self,
        agent: &crate::agent_execution::Agent,
        display: crate::workspace_model::views::ManagedDisplay,
    ) -> Option<Task<Message>> {
        self.adopt_execution_agent_display_with_channels(agent, display, None)
    }

    fn adopt_execution_agent_display_with_channels(
        &mut self,
        agent: &crate::agent_execution::Agent,
        display: crate::workspace_model::views::ManagedDisplay,
        channels: Option<&ManagedChannels>,
    ) -> Option<Task<Message>> {
        let session = match display.pane.as_ref().map(|pane| &pane.kind) {
            Some(CardKind::Chat(session)) => {
                crate::agent_execution::HostedSession::Chat(session.clone())
            }
            Some(CardKind::Terminal(session)) => {
                crate::agent_execution::HostedSession::Terminal(session.clone())
            }
            Some(_) => return None,
            None if agent.spec.surface == crate::agent_execution::Surface::Terminal => {
                crate::agent_execution::HostedSession::Terminal(agent.console.clone()?)
            }
            None => agent.session.clone()?,
        };
        self.adopt_execution_agent_resolved_session(agent, display, session, channels)
    }

    pub(super) fn adopt_execution_agent_activation_display(
        &mut self,
        agent: &crate::agent_execution::Agent,
        display: crate::workspace_model::views::ManagedDisplay,
        session: crate::agent_execution::HostedSession,
    ) -> Option<Task<Message>> {
        use crate::agent_execution::HostedSession;
        if !session.has_complete_proof() {
            return None;
        }
        let owned = agent
            .session
            .as_ref()
            .is_some_and(|current| current.same_process(&session))
            || agent.console.as_ref().is_some_and(|current| {
                HostedSession::Terminal(current.clone()).same_process(&session)
            });
        let saved_matches = match display.pane.as_ref().map(|pane| &pane.kind) {
            Some(CardKind::Chat(current)) => {
                HostedSession::Chat(current.clone()).same_process(&session)
            }
            Some(CardKind::Terminal(current)) => {
                HostedSession::Terminal(current.clone()).same_process(&session)
            }
            Some(_) => false,
            None => true,
        };
        if !owned || !saved_matches {
            return None;
        }
        self.adopt_execution_agent_resolved_session(agent, display, session, None)
    }

    fn adopt_execution_agent_resolved_session(
        &mut self,
        agent: &crate::agent_execution::Agent,
        display: crate::workspace_model::views::ManagedDisplay,
        session: crate::agent_execution::HostedSession,
        channels: Option<&ManagedChannels>,
    ) -> Option<Task<Message>> {
        use crate::agent_execution::{HostedSession, Origin, Placement};

        if self.workspace_write_held() {
            // Read-only selection still reveals an already mounted pane.
            // Its late metadata and any separate placement are derived from
            // the writable snapshot, which owns managed adoption.
            return None;
        }
        // A pane written before the provider named the thread shows the
        // agent's process without the ID the agent holds; the card takes it.
        let session = match (&session, &agent.session) {
            (HostedSession::Chat(shown), Some(HostedSession::Chat(saved)))
                if crate::chat::is_first_stable_identity_update(shown, saved) =>
            {
                HostedSession::Chat(saved.clone())
            }
            _ => session,
        };
        let placement = &display.scope;
        if !session.has_complete_proof()
            || self
                .shared_views
                .closed
                .contains(&CardId::from_uuid(agent.id.as_uuid()))
            || agent.closed
            || matches!(placement, Placement::Channel(channel) if self.channel_ui.is_deleting(*channel) || self.channel_ui.was_deleted(*channel))
        {
            return None;
        }
        let channel_index = match placement {
            Placement::Channel(id) => Some(match channels {
                Some(channels) => *channels.positions.get(id)?,
                None => self
                    .durable
                    .channels
                    .iter()
                    .position(|channel| channel.id == *id)?,
            }),
            Placement::Worktree { path, .. } => {
                if self.project_ui.deleting_directory(path)
                    || self.worktree_view_scope(path).as_ref() != Some(placement)
                {
                    return None;
                }
                None
            }
        };
        let active = match placement {
            Placement::Channel(id) => self.durable.active_channel == Some(*id),
            Placement::Worktree { path, .. } => {
                self.durable.active_channel.is_none()
                    && self.active_workspace.as_ref() == Some(path)
            }
        };
        let card_id = CardId::from_uuid(agent.id.as_uuid());
        let automation = matches!(agent.origin, Origin::Automation { .. });
        // Canonical projection may install this proved successor after adoption
        // sees the old local descriptor. Its label is ready when that happens;
        // a replacement that matches neither source never inherits the label.
        if self.chrome_ui.agent_title_sources.get(&card_id) != Some(&session)
            && self
                .chrome_ui
                .agent_labels
                .get(&agent.id)
                .is_some_and(|title| crate::names::normalize_card_name(title).is_some())
        {
            self.chrome_ui
                .agent_title_sources
                .insert(card_id, session.clone());
        }
        // Includes tombstones: an explicit local close is never undone by an
        // old model read, a reconnect, or another window observing this agent.
        if let Some(existing) = self.card_state(card_id) {
            if !existing.existence.is_open() {
                return None;
            }
            let learn = match (&existing.kind, &session) {
                (CardKind::Chat(current), HostedSession::Chat(saved))
                    if crate::agent_execution::same_chat_process(current, saved) =>
                {
                    crate::chat::is_first_stable_identity_update(current, saved)
                }
                (CardKind::Terminal(current), HostedSession::Terminal(saved))
                    if crate::agent_execution::same_terminal_process(current, saved) =>
                {
                    false
                }
                _ => return None,
            };
            let learned = if learn
                && let HostedSession::Chat(saved) = &session
                && let Some(card) = self.card_state_mut(card_id)
            {
                card.kind = CardKind::Chat(saved.clone());
                true
            } else {
                false
            };
            let Some(saved) = display.pane.as_ref() else {
                return learned.then(Task::none);
            };
            let in_place = match placement {
                Placement::Channel(channel) => {
                    if let Some(channels) = channels {
                        channels.owners.get(&card_id) == Some(channel)
                    } else {
                        self.durable.channels[channel_index?]
                            .cards
                            .contains(&card_id)
                    }
                }
                Placement::Worktree { path, .. } => {
                    let channeled = match channels {
                        Some(channels) => channels.owners.contains_key(&card_id),
                        None => self
                            .durable
                            .channels
                            .iter()
                            .any(|owner| owner.cards.contains(&card_id)),
                    };
                    !channeled && self.durable.card_scopes.get(&card_id) == Some(path)
                }
            };
            if in_place {
                return learned.then(Task::none);
            }
            let durable = Arc::make_mut(&mut self.durable);
            durable
                .worktree_focus
                .retain(|_, focused| *focused != card_id);
            for channel in &mut durable.channels {
                channel.cards.retain(|id| *id != card_id);
                if channel.focused == Some(card_id) {
                    channel.focused = channel.cards.first().copied();
                }
            }
            if let Some(index) = channel_index {
                durable.channels[index].cards.push(card_id);
                durable.channels[index].focused.get_or_insert(card_id);
                self.worktree_owners.remove(&card_id);
                match &saved.scope {
                    Some(scope) => {
                        durable.card_scopes.insert(card_id, scope.clone());
                    }
                    None => {
                        durable.card_scopes.remove(&card_id);
                    }
                }
            } else if let Placement::Worktree { path, .. } = placement {
                durable.card_scopes.insert(card_id, path.clone());
                durable
                    .worktree_focus
                    .entry(path.clone())
                    .or_insert(card_id);
                self.worktree_owners.insert(card_id, path.clone());
            }
            return Some(self.refresh_managed_display_strip(automation.then_some(card_id)));
        }
        let kind = match &session {
            HostedSession::Chat(session) => CardKind::Chat(session.clone()),
            HostedSession::Terminal(session) => CardKind::Terminal(session.clone()),
        };
        let label = self.chrome_ui.agent_labels.get(&agent.id);
        if !automation && label.is_none() {
            return None;
        }
        let title = display
            .pane
            .as_ref()
            .map(|pane| &pane.title)
            .into_iter()
            .chain(label)
            .find(|title| crate::names::normalize_card_name(title).is_some())
            .cloned()
            .unwrap_or_else(|| if automation { "Automation" } else { "Agent" }.into());
        let card = CardState {
            id: card_id,
            generation: self.durable.generation,
            title: title.clone(),
            width_fraction: display
                .pane
                .as_ref()
                .map_or(self.settings.default_column_fraction, |pane| {
                    pane.width_fraction
                }),
            existence: Existence::Open,
            kind,
        };
        let durable = Arc::make_mut(&mut self.durable);
        durable.cards.push(card.clone());
        let scope_path = match placement {
            Placement::Worktree { path, .. } => path.clone(),
            Placement::Channel(_) => display
                .pane
                .as_ref()
                .and_then(|pane| pane.scope.clone())
                .unwrap_or_else(|| agent.spec.target.directory.clone()),
        };
        durable.card_scopes.insert(card_id, scope_path.clone());
        if let Some(index) = channel_index {
            let channel = &mut durable.channels[index];
            channel.cards.push(card_id);
            channel.focused.get_or_insert(card_id);
        } else {
            durable
                .worktree_focus
                .entry(scope_path.clone())
                .or_insert(card_id);
            self.worktree_owners.insert(card_id, scope_path);
        }
        // Pane names live in the window's settings, which must follow the
        // registry's, or the next start migrates this view again (#3032).
        if let Some(pane) = &display.pane {
            self.project_agent_name(pane);
        }
        let save_title = display.pane.as_ref().is_some_and(|pane| {
            let changed = self.chrome_ui.user_titles.get(&card_id) != pane.user_title.as_ref();
            match &pane.user_title {
                Some(title) => {
                    self.chrome_ui.user_titles.insert(card_id, title.clone());
                }
                None => {
                    self.chrome_ui.user_titles.remove(&card_id);
                }
            }
            // Held by the registry, as the shared projection records it.
            let published = if pane.user_title.is_some() {
                self.chrome_ui.published_titles.insert(card_id)
            } else {
                self.chrome_ui.published_titles.remove(&card_id)
            };
            changed || published
        });
        let save_title = if save_title {
            self.save_settings_task(false)
        } else {
            Task::none()
        };
        self.cards.insert(card_id, CardRuntime::Loading);
        self.register_presence(card_id, Exposure::Offscreen, Residency::Cold);
        // Native chats keep a lightweight attachment even offscreen, just as
        // initialize_runtimes does after a window restart. The deferred
        // lifecycle hydrator only starts terminal/browser surfaces; leaving a
        // newly adopted chat Loading there would never subscribe to its actor.
        let attach = match &session {
            HostedSession::Chat(session) => {
                if automation && self.durable.kept_chat_drafts.contains_key(&card_id) {
                    self.reclaim_kept_draft_for_actor(card_id);
                }
                self.open_chat(card_id, session.clone(), crate::chat::Intent::Restore)
            }
            HostedSession::Terminal(_) => Task::none(),
        };
        let attach = Task::batch([attach, save_title]);
        // The workspace's strip holds only its slots.
        if !active || self.slots_shown() {
            return Some(attach);
        }
        let task = WorkspaceCard::new(card_id, title, CardWidth::Fraction(card.width_fraction))
            .and_then(|item| {
                self.workspace
                    .add_card(item, self.workspace.cards().len(), false)
            })
            .map(|update| {
                if automation {
                    self.workspace.discard_widget_focus_request(card_id);
                }
                self.apply_viewport(update, true, DurableChange::None)
            })
            .unwrap_or_else(|error| {
                self.status = Some(TransientNotice::error(error.to_string()));
                Task::none()
            });
        Some(Task::batch([attach, task]))
    }

    /// Takes the shared half of a channel this window already has.
    fn absorb_shared_channel(&mut self, index: usize, shared: &ModelChannel) -> bool {
        self.absorb_agent_channel_name(shared);
        let local = &self.durable.channels[index];
        if self.project_ui.channel_is_parked(local) {
            return false;
        }
        // The shared title wins even where this window's own derivation would
        // differ: one window deferring is better than two windows showing one
        // channel under two names.
        let retitle = local.title != shared.title || local.title_source != shared.title_source;
        // A rank the registry has not assigned yet must not overwrite one it
        // has, which is what a folded create carries until a read supplies the
        // real one.
        let rerank = shared.ordinal != PENDING_ORDINAL && local.ordinal != shared.ordinal;
        // The registry's spelling of the checkout is the one every window and
        // the CLI compare.
        let recheckout = local.checkout != shared.checkout;
        // The registry naming a channel is the proof this window is looking for:
        // from here its absence is a deletion rather than ignorance.
        let record = !local.shared;
        if !retitle && !rerank && !recheckout && !record {
            return false;
        }
        // A name cleared in another window asks for the automatic one, which
        // this window offers if it runs the channel's conversation. A model
        // older than this window's own rename looks the same, so a rename
        // the registry has not answered is not forgotten (see
        // `channel_is_named`): the registry refuses the offer once it holds
        // the new name, whose receipt then restores it. A clear after that
        // answer leaves the channel unnamed.
        let cleared = retitle && !local.title.is_empty() && shared.title.is_empty();
        let channel = &mut Arc::make_mut(&mut self.durable).channels[index];
        if retitle {
            channel.title = shared.title.clone();
            channel.title_source = shared.title_source;
        }
        if rerank {
            channel.ordinal = shared.ordinal;
        }
        if recheckout {
            channel.checkout = shared.checkout.clone();
        }
        channel.shared = true;
        if cleared {
            self.offer_channel_name_again(shared.id);
        }
        true
    }

    /// Takes the name an agent gave `shared`, which the rename dialog offers
    /// once the person's name is cleared.
    fn absorb_agent_channel_name(&mut self, shared: &ModelChannel) {
        let names = &mut self.channel_ui.agent_names;
        match &shared.agent_title {
            Some(name) if names.get(&shared.id) != Some(name) => {
                names.insert(shared.id, name.clone());
            }
            Some(_) => {}
            None => {
                names.remove(&shared.id);
            }
        }
    }

    /// Shows a channel this window does not have.
    fn adopt_shared_channel(
        &mut self,
        shared: &ModelChannel,
        project: Option<&ModelProject>,
    ) -> Adoption {
        let Some(project_id) = self.project_for_repository(&shared.repository) else {
            return self
                .start_shared_checkout(&shared.repository, project, None)
                .map_or(Adoption::Retained, Adoption::Opening);
        };
        self.absorb_agent_channel_name(shared);
        Arc::make_mut(&mut self.durable)
            .channels
            .push(ProjectChannel {
                title_source: shared.title_source,
                id: shared.id,
                project_id,
                title: shared.title.clone(),
                ordinal: shared.ordinal,
                // Adopted from the registry, so the registry demonstrably holds
                // it: this window may retire it when it later disappears.
                shared: true,
                // Adoption creates the scope, never a conversation. A local
                // creation opens one because the user just asked for somewhere
                // to talk; N windows adopting one channel must not start N
                // conversations inside it.
                cards: Vec::new(),
                focused: None,
                checkout: shared.checkout.clone(),
            });
        self.sidebar_state.reveal_project(project_id);
        Adoption::Applied
    }

    /// Opens a shared project or applies a checkout name another window found.
    fn adopt_shared_project(&mut self, shared: &ModelProject) -> Adoption {
        if self.project_ui.closed.contains(&shared.repository) {
            return Adoption::Retained;
        }
        if let Some(project_id) = self.project_for_repository(&shared.repository) {
            if crate::device::is_remote()
                && !self
                    .device_ui
                    .repositories_read
                    .contains(&shared.repository)
            {
                return Adoption::Opening(self.project_load_task(
                    shared.repository.clone(),
                    Some(project_id),
                    false,
                    Some(shared.kind),
                ));
            }
            if let Some(name) = self
                .sidebar_model
                .project(project_id)
                .and_then(|project| learned_project_name(project, shared))
            {
                let project = self
                    .sidebar_model
                    .projects
                    .iter_mut()
                    .find(|project| project.id == project_id)
                    .expect("the project was just matched");
                project.set_name(name.to_owned());
                if let Some(session) = &self.session {
                    session.save_project(ProjectState {
                        id: project_id,
                        generation: 0,
                        repository: shared.repository.clone(),
                        name: name.to_owned(),
                        kind: shared.kind,
                        existence: Existence::Open,
                    });
                }
                return Adoption::Applied;
            }
            return Adoption::Retained;
        }
        if crate::device::is_remote() {
            return self.adopt_device_project(shared);
        }
        self.start_shared_checkout(&shared.repository, Some(shared), None)
            .map_or(Adoption::Retained, Adoption::Opening)
    }

    /// A device's model is already authoritative about its repository. Loading
    /// that path through the displaying computer would inspect another host's
    /// filesystem, and cannot supply any additional project metadata.
    fn adopt_device_project(&mut self, shared: &ModelProject) -> Adoption {
        if self.project_ui.closed.contains(&shared.repository)
            || self
                .sidebar_model
                .projects
                .iter()
                .any(|project| project.repository == shared.repository)
        {
            return Adoption::Retained;
        }
        let project = ProjectState {
            id: ProjectId::new(),
            generation: 0,
            name: shared.name.clone(),
            repository: shared.repository.clone(),
            kind: shared.kind,
            existence: Existence::Open,
        };
        if let Some(session) = &self.session {
            session.save_project(project.clone());
        }
        self.sidebar_model.projects.push(
            SidebarProject::new(
                project.id,
                RepositoryId(project.id.as_uuid()),
                project.name,
                project.repository,
                Vec::new(),
                Vec::new(),
            )
            .with_kind(project.kind),
        );
        self.order_sidebar_projects();
        self.sidebar_model.data_state = SidebarDataState::Ready;
        Adoption::Opening(self.project_load_task(
            shared.repository.clone(),
            Some(project.id),
            false,
            Some(shared.kind),
        ))
    }

    /// Lists the sidebar's projects in the order every window shares, once
    /// anyone arranged them, or else in the order this window arranged before
    /// the order was shared. A device window has only the shared order: until
    /// someone arranges the device's projects, it lists them by path as the
    /// device's own windows do. The window keeps the shared order's projects
    /// as its own order too, so it opens in that order before the daemon
    /// answers, and lists the rest by path as the registry does. Whether the
    /// sidebar changed.
    pub(super) fn order_sidebar_projects(&mut self) -> bool {
        if self.workspace_model.project_order.is_empty() && !crate::device::is_remote() {
            self.sidebar_model
                .apply_project_order(&self.durable.project_order);
            return false;
        }
        let order = &self.workspace_model.project_order;
        let mut ranks = HashMap::with_capacity(order.len());
        for (rank, repository) in order.iter().enumerate() {
            // A repeated path in an older snapshot keeps its first rank.
            ranks.entry(repository.as_path()).or_insert(rank);
        }
        let moved = self.sidebar_model.apply_shared_project_order(&ranks);
        let arranged = self
            .sidebar_model
            .projects
            .iter()
            .take_while(|project| ranks.contains_key(project.repository.as_path()))
            .map(|project| project.id);
        if !self
            .durable
            .project_order
            .iter()
            .copied()
            .eq(arranged.clone())
        {
            Arc::make_mut(&mut self.durable).project_order = arranged.collect();
        }
        moved
    }

    /// Offers the registry the order this window arranged before the order of
    /// projects was shared, once per registry. The registry takes it only
    /// while nobody has arranged the projects, so the first window to carry
    /// one over sets it and every later one adopts it.
    ///
    /// A device window leaves this to the device's own windows: the order it
    /// saved is one it arranged while it could not see theirs.
    fn seed_project_order(&mut self) {
        if self.shared_views.project_order_offered
            || self.workspace_write_held()
            || self.workspace_model.identity == NO_REGISTRY
            || !self.workspace_model.project_order.is_empty()
            || crate::device::is_remote()
        {
            return;
        }
        let arranged: Vec<_> = self
            .durable
            .project_order
            .iter()
            .filter_map(|id| self.sidebar_model.project(*id))
            .collect();
        // The registry leaves out a project it doesn't hold, so wait for every
        // arranged project this window will open there, still loading or only
        // now introduced, rather than lose its place.
        if arranged.iter().any(|project| {
            project.unreachable.is_none()
                && !self.project_ui.closed.contains(&project.repository)
                && !self
                    .workspace_model
                    .closed_projects
                    .contains(&project.repository)
                && self.workspace_model.project(&project.repository).is_none()
        }) {
            return;
        }
        let order: Vec<PathBuf> = arranged
            .into_iter()
            .map(|project| project.repository.clone())
            .collect();
        self.shared_views.project_order_offered = true;
        if !order.is_empty() {
            self.publish_model_edit(ModelEdit::SeedProjectOrder { order });
        }
    }

    /// Moves a project in every window's sidebar. This window moves it at once;
    /// the registry's answer then settles the order every window shows, which
    /// is the same one unless another window moved a project meanwhile.
    pub(super) fn reorder_sidebar_project(
        &mut self,
        project: crate::model::ProjectId,
        before: Option<crate::model::ProjectId>,
    ) -> Task<Message> {
        if self.refuse_workspace_write() {
            return Task::none();
        }
        let repository = |id| {
            self.sidebar_model
                .project(id)
                .map(|project| project.repository.clone())
        };
        let Some(source) = repository(project) else {
            return Task::none();
        };
        let before_repository = match before {
            Some(id) => match repository(id) {
                Some(repository) => Some(repository),
                None => return Task::none(),
            },
            None => None,
        };
        // A first arrangement starts from the order drawn, so a project
        // that cannot be read yet keeps its place rather than falling last.
        let fallback = self.sidebar_model.listed_repositories();
        if !self.sidebar_model.reorder_project(project, before) {
            return Task::none();
        }
        Arc::make_mut(&mut self.durable).project_order = self
            .sidebar_model
            .projects
            .iter()
            .map(|project| project.id)
            .collect();
        self.persist();
        if self.workspace_model.identity != NO_REGISTRY {
            let edit = ModelEdit::ReorderProjects {
                source,
                before: before_repository,
                fallback,
            };
            // The shared order moves with it, so a reconciliation before the
            // registry answers keeps the project where the user put it.
            let model = &self.workspace_model;
            let order = project_order_after(&model.project_order, &edit, |repository| {
                model.project(repository).is_some()
            });
            if self.publish_model_edit(edit) {
                self.shared_views.project_moves_in_flight += 1;
                if let Some(order) = order {
                    self.workspace_model.project_order = order;
                    // Already in this order; this ranks the projects anew,
                    // so an unavailable one keeps its place among them.
                    self.order_sidebar_projects();
                    return Task::none();
                }
            }
        }
        if self.workspace_model.project_order.is_empty() && !crate::device::is_remote() {
            self.sidebar_model
                .apply_project_order(&self.durable.project_order);
        }
        Task::none()
    }

    /// Repository reads and startup restoration resolve local project keys.
    /// Reconciliation only compares those keys and aliases proved by a read.
    pub(super) fn project_for_repository(&self, repository: &Path) -> Option<ProjectId> {
        self.sidebar_model
            .projects
            .iter()
            .find(|project| project.repository == repository)
            .map(|project| project.id)
            .or_else(|| {
                let (id, resolved) = self.shared_project_recovery.alias(repository)?;
                self.sidebar_model
                    .project(id)
                    .is_some_and(|project| project.repository == resolved)
                    .then_some(id)
            })
    }

    /// Keeps the durable channels in the registry's ascending rank order.
    ///
    /// The sidebar renders them reversed, so one sort here is what makes every
    /// window agree about which channel is on top. A stable sort is required:
    /// channels that share a rank - the unranked ones a registryless window
    /// creates - keep the order they were created in.
    pub(super) fn sort_durable_channels(&mut self) {
        // A create echo proves existence before it supplies a rank. Pending
        // local and folded remote creations must remain newer than a preceding
        // acknowledgement even when the registry was far ahead of this window.
        let has_pending = self
            .durable
            .channels
            .iter()
            .any(|channel| !channel.shared || channel.ordinal == PENDING_ORDINAL)
            || self
                .workspace_model
                .channels
                .iter()
                .any(|channel| channel.ordinal == PENDING_ORDINAL);
        if has_pending {
            let ranks: std::collections::HashMap<_, _> = self
                .workspace_model
                .channels
                .iter()
                .map(|channel| (channel.id, channel.ordinal))
                .collect();
            let pending = |channel: &ProjectChannel| {
                !channel.shared
                    || channel.ordinal == PENDING_ORDINAL
                    || ranks.get(&channel.id) == Some(&PENDING_ORDINAL)
            };
            let mut provisional: Vec<_> = self
                .durable
                .channels
                .iter()
                .enumerate()
                .filter(|(_, channel)| pending(channel))
                .map(|(index, channel)| (index, channel.ordinal))
                .collect();
            if !provisional.is_empty() {
                provisional.sort_by_key(|(_, ordinal)| *ordinal);
                let highest = self
                    .workspace_model
                    .channels
                    .iter()
                    .map(|channel| channel.ordinal)
                    .chain(
                        self.durable
                            .channels
                            .iter()
                            .filter(|channel| !pending(channel))
                            .map(|channel| channel.ordinal),
                    )
                    .filter(|ordinal| *ordinal != PENDING_ORDINAL)
                    .max()
                    .unwrap_or(0);
                let mut next = Some(highest);
                let updates: Vec<_> = provisional
                    .into_iter()
                    .filter_map(|(index, ordinal)| {
                        next = next
                            .and_then(|rank| rank.checked_add(1))
                            .filter(|rank| *rank != PENDING_ORDINAL);
                        let rank = next.unwrap_or(PENDING_ORDINAL);
                        (rank != ordinal).then_some((index, rank))
                    })
                    .collect();
                if !updates.is_empty() {
                    let durable = Arc::make_mut(&mut self.durable);
                    for (index, rank) in updates {
                        durable.channels[index].ordinal = rank;
                    }
                }
            }
        }
        if self
            .durable
            .channels
            .is_sorted_by_key(|channel| channel.ordinal)
        {
            return;
        }
        Arc::make_mut(&mut self.durable)
            .channels
            .sort_by_key(|channel| channel.ordinal);
    }

    /// The rank a channel created here takes until the registry answers.
    ///
    /// One more than the highest rank this window knows, which is what the
    /// registry itself would assign when the two are in step - and when they
    /// are not, the answer to the publish corrects it. A single sentinel rank
    /// would not do: two channels created before either answer arrived would
    /// tie, and the newer of them would not be the one on top.
    pub(super) fn next_provisional_ordinal(&self) -> u32 {
        self.durable
            .channels
            .iter()
            .map(|channel| channel.ordinal)
            .chain(
                self.workspace_model
                    .channels
                    .iter()
                    .map(|channel| channel.ordinal),
            )
            .filter(|ordinal| *ordinal != PENDING_ORDINAL)
            .max()
            .unwrap_or(0)
            .saturating_add(1)
    }

    /// Publishes this window's creation of a channel.
    pub(super) fn publish_channel_creation(&mut self, id: ChannelId, project_id: ProjectId) {
        let Some(project) = self.sidebar_model.project(project_id) else {
            return;
        };
        let repository = project.repository.clone();
        // Open the project before its first channel, including if the
        // registry was replaced while these edits waited in the queue.
        // Use its known name when the window still shows a fallback.
        let name = self
            .workspace_model
            .project(&repository)
            .and_then(|known| learned_project_name(project, known))
            .unwrap_or(&project.name)
            .to_owned();
        self.publish_model_edit(ModelEdit::OpenProject {
            kind: project.kind,
            repository: repository.clone(),
            name,
        });
        // A new channel's title is empty; a revived one keeps the name it had.
        let (title, title_source, checkout) = self
            .durable
            .channels
            .iter()
            .find(|channel| channel.id == id)
            .map(|channel| {
                (
                    channel.title.clone(),
                    channel.title_source,
                    channel.checkout.clone(),
                )
            })
            .unwrap_or_default();
        self.publish_model_edit(ModelEdit::CreateChannel {
            id,
            repository,
            title,
            title_source,
            checkout,
        });
    }

    /// Publishes a channel this window holds and the registry has never heard
    /// of, which is how a window that predates the registry - or that was open
    /// while a replacement one was created - introduces what it already has.
    ///
    /// `model` is the registry's model, which a reconciliation holds apart
    /// from the window while it runs; `opened` holds the repositories this
    /// pass has already opened.
    fn publish_shared_channel(
        &mut self,
        id: ChannelId,
        model: &WorkspaceModel,
        opened: &mut HashSet<PathBuf>,
        repositories: Option<&[&Path]>,
        retry: bool,
    ) {
        let Some(channel) = self.durable.channels.iter().find(|local| local.id == id) else {
            return;
        };
        let title = channel.title.clone();
        let title_source = channel.title_source;
        let checkout = channel.checkout.clone();
        let scope = crate::workspace_model::views::Scope::Channel(id);
        if matches!(
            self.shared_views.awaiting_saved_checkouts.get(&scope),
            Some(SavedCheckoutWait::Publication { .. })
        ) {
            return;
        }
        let project_id = channel.project_id;
        let Some(project) = self.sidebar_model.project(project_id) else {
            if checkout.is_some()
                && !self
                    .shared_views
                    .refused_saved_checkouts
                    .contains_key(&scope)
            {
                self.shared_views
                    .awaiting_saved_checkouts
                    .insert(scope, SavedCheckoutWait::Project);
            }
            return;
        };
        self.shared_views.awaiting_saved_checkouts.remove(&scope);
        let repository = project.repository.clone();
        if self.project_ui.closed.contains(&repository) {
            return;
        }
        if self
            .shared_views
            .refused_saved_checkouts
            .contains_key(&scope)
            && !repositories.is_some_and(|paths| paths.contains(&repository.as_path()))
        {
            return;
        }
        let saved_checkout_attempt = checkout.is_some().then(uuid::Uuid::new_v4);
        let checkout = if let Some(checkout) = checkout {
            // A missing worktree validates, so what fails at its path is
            // something else in its place, unless it still claims to be this
            // worktree. A repository or a path that cannot be read is
            // explained by its error instead.
            let validated = canonical_repository(&repository)
                .map_err(|error| CheckoutRefusal::Failed {
                    error,
                    present: false,
                })
                .and_then(|repository| {
                    crate::workspace_model::canonical_channel_checkout(&repository, &checkout)
                        .map_err(|error| {
                            let present = std::fs::symlink_metadata(&checkout).is_ok();
                            if present && !claims_worktree(&repository, &checkout) {
                                CheckoutRefusal::Occupied
                            } else {
                                CheckoutRefusal::Failed { error, present }
                            }
                        })
                });
            match validated {
                Ok(checkout) => checkout,
                Err(refusal) => {
                    // Keep the saved path so a later reconciliation can retry.
                    tracing::debug!(channel = %id, ?refusal, "Deferred publication of a saved channel");
                    self.shared_views
                        .refuse_saved_checkout(scope, retry, refusal);
                    return;
                }
            }
        } else {
            None
        };
        if model.project(&repository).is_none() && opened.insert(repository.clone()) {
            self.publish_model_edit(ModelEdit::OpenProject {
                repository: repository.clone(),
                name: project.name.clone(),
                kind: project.kind,
            });
        }
        // Carrying the title this window already derived, unlike a fresh
        // creation: a channel being reintroduced has a name the user has seen,
        // and publishing it empty would blank it in every other window.
        let mut request = ModelRequest::from(ModelEdit::CreateChannel {
            id,
            repository,
            title,
            title_source,
            checkout,
        });
        request.saved_checkout_attempt = saved_checkout_attempt;
        if let Some(admission) = self.workspace_write_admission() {
            let queued = self.publish_model_request(&admission, request);
            if let Some(attempt) = saved_checkout_attempt {
                if queued {
                    // A seed for a nonexistent channel is a no-op. Wait for
                    // the daemon to publish the channel row before seeding.
                    self.shared_views
                        .awaiting_saved_checkouts
                        .insert(scope, SavedCheckoutWait::Publication { attempt, retry });
                } else {
                    self.shared_views.refuse_saved_checkout(
                        scope,
                        retry,
                        CheckoutRefusal::Failed {
                            error: "the workspace service's request queue is closed".into(),
                            present: false,
                        },
                    );
                }
            }
        }
    }

    pub(super) fn cancel_published_project_reopen(&mut self, repository: &Path) {
        if let Some(reopen) = self.project_ui.published_reopens.remove(repository) {
            reopen.cancelled.cancel();
        }
    }

    pub(super) fn project_close_observations(&self) -> super::project_ui::ProjectCloseObservations {
        let mut closed = self
            .project_ui
            .closed
            .iter()
            .cloned()
            .map(|path| (path, None))
            .collect::<super::project_ui::ProjectCloseObservations>();
        let registry = self.workspace_model.identity;
        if registry != NO_REGISTRY {
            for path in &self.workspace_model.closed_projects {
                let through = self
                    .shared_views
                    .metadata_revisions
                    .get(&MetadataKey::Project(path.clone()))
                    .copied()
                    .unwrap_or_default()
                    .max(self.shared_views.snapshot_sequence);
                closed.insert(
                    path.clone(),
                    Some(crate::workspace_model::ProjectCloseObservation { registry, through }),
                );
            }
        }
        closed
    }

    /// An accepted open consumes the close these pickers agreed to lift.
    /// Leave the repository reads running, but let a subsequent close stop
    /// them just as it would stop a read of an already open project.
    fn observe_project_reopened(&mut self, repository: &Path) {
        self.cancel_published_project_reopen(repository);
        self.project_ui
            .reopening
            .retain(|_, target| target.repository != repository);
        for closed_at_selection in self.project_ui.resolving_picks.values_mut() {
            closed_at_selection.remove(repository);
        }
    }

    fn rebind_published_project_reopens(&mut self) -> HashSet<PathBuf> {
        let mut opened = HashSet::new();
        if self.workspace_write_held() {
            return opened;
        }
        let identity = self.workspace_model.identity;
        let reopens = self
            .project_ui
            .published_reopens
            .iter()
            .filter(|(_, reopen)| {
                reopen.observed_close.registry != identity || reopen.cancelled.is_cancelled()
            })
            .map(|(repository, reopen)| (repository.clone(), Arc::clone(reopen)))
            .collect::<Vec<_>>();
        for (repository, reopen) in reopens {
            reopen.cancelled.cancel();
            if self.workspace_model.closed_projects.contains(&repository) {
                self.settle_project_reopen(&repository, &reopen);
                self.status = Some(TransientNotice::warning(
                    "The replacement registry has this project closed. Open it again.",
                ));
            } else if self.workspace_model.project(&repository).is_some() {
                self.settle_project_reopen(&repository, &reopen);
            } else if self.publish_model_edit(ModelEdit::OpenProject {
                repository: repository.clone(),
                name: reopen.name.clone(),
                kind: reopen.kind,
            }) {
                self.settle_project_reopen(&repository, &reopen);
                opened.insert(repository);
            }
        }
        opened
    }

    fn settle_project_reopen(&mut self, repository: &Path, reopen: &Arc<ProjectReopen>) -> bool {
        if !self
            .project_ui
            .published_reopens
            .get(repository)
            .is_some_and(|pending| Arc::ptr_eq(pending, reopen))
        {
            return false;
        }
        self.project_ui.published_reopens.remove(repository);
        self.project_ui
            .reopening
            .retain(|_, target| target.repository != repository);
        true
    }

    /// Publishes a project this window opened.
    pub(super) fn publish_project_opened(&mut self, project_id: ProjectId) {
        let Some(project) = self.sidebar_model.project(project_id) else {
            return;
        };
        if self.project_ui.closed.contains(&project.repository) {
            return;
        }
        let repository = project.repository.clone();
        let name = project.name.clone();
        let kind = project.kind;
        self.project_ui.opened.insert(repository.clone());
        if let Some(target) = self.project_ui.reopening.get(&project_id) {
            let observed = target.observed;
            let queued = self.publish_picked_project(repository, name, kind, observed, None);
            if !queued || observed.is_none_or(|seen| seen.registry != self.workspace_model.identity)
            {
                self.project_ui.reopening.remove(&project_id);
            }
        } else if !holds_project(&self.workspace_model, &repository, &name, kind) {
            self.publish_model_edit(ModelEdit::OpenProject {
                repository,
                name,
                kind,
            });
        }
    }

    pub(super) fn publish_picked_project(
        &mut self,
        repository: PathBuf,
        name: String,
        kind: crate::model::ProjectKind,
        observed: Option<crate::workspace_model::ProjectCloseObservation>,
        device_project_pick: Option<Arc<DeviceProjectPick>>,
    ) -> bool {
        let Some(admission) = self.workspace_write_admission() else {
            return false;
        };
        if device_project_pick.is_some() && self.shared_views.registry_unavailable {
            return false;
        }
        let identity = self.workspace_model.identity;
        let known_closed = self.workspace_model.closed_projects.contains(&repository);
        let mut request = match observed.filter(|observed| observed.registry == identity) {
            Some(observed_close) => {
                let mut request = ModelRequest::from(ModelEdit::ReopenProject {
                    repository,
                    name: name.clone(),
                    kind,
                });
                request.reopen = Some(Arc::new(ProjectReopen {
                    observed_close,
                    cancelled: CancellationToken::new(),
                    name,
                    kind,
                }));
                request
            }
            None if known_closed => {
                self.status = Some(TransientNotice::warning(
                    "The project closed while it was opening. Open it again.",
                ));
                return false;
            }
            None => ModelEdit::OpenProject {
                repository,
                name,
                kind,
            }
            .into(),
        };
        request.device_project_pick = device_project_pick;
        self.publish_model_request(&admission, request)
    }

    /// Introduces reachable local projects to a successor registry. A load
    /// still underway publishes against the successor when it finishes. The
    /// successor's project closes stay in force until the user sees them.
    fn introduce_open_projects(&mut self, model: &WorkspaceModel, opened: &mut HashSet<PathBuf>) {
        let unknown = self
            .sidebar_model
            .projects
            .iter()
            .filter(|project| {
                self.project_ui.opened.contains(&project.repository)
                    && project.unreachable.is_none()
                    && !self.project_ui.closed.contains(&project.repository)
                    && !model.closed_projects.contains(&project.repository)
                    && !holds_project(model, &project.repository, &project.name, project.kind)
                    && opened.insert(project.repository.clone())
            })
            .map(|project| ModelEdit::OpenProject {
                repository: project.repository.clone(),
                name: project.name.clone(),
                kind: project.kind,
            })
            .collect::<Vec<_>>();
        for edit in unknown {
            self.publish_model_edit(edit);
        }
    }

    /// Queues one shared-model edit without waiting for it.
    ///
    /// A redraw must never wait on the daemon, so this only queues: the
    /// publisher thread owns the connection and the retry, and the window learns
    /// the outcome as an update like any other.
    /// Whether the edit was queued.
    pub(super) fn publish_model_edit(&mut self, edit: ModelEdit) -> bool {
        let Some(admission) = self.workspace_write_admission() else {
            return false;
        };
        self.publish_admitted_model_edit(&admission, edit)
    }

    pub(super) fn workspace_write_admission(&self) -> Option<WorkspaceWriteAdmission> {
        (!self.workspace_write_held()).then_some(WorkspaceWriteAdmission(()))
    }

    pub(super) fn publish_admitted_model_edit(
        &mut self,
        admission: &WorkspaceWriteAdmission,
        edit: ModelEdit,
    ) -> bool {
        self.publish_model_request(admission, edit.into())
    }

    pub(super) fn publish_peer_presentation_retry(&mut self, edit: ModelEdit) -> bool {
        let Some(admission) = self.workspace_write_admission() else {
            return false;
        };
        let request = ModelRequest {
            peer_presentation_retry: true,
            ..edit.into()
        };
        self.publish_model_request(&admission, request)
    }

    pub(super) fn publish_pending_pane_close(
        &mut self,
        close: &crate::workspace_model::views::PendingPaneClose,
        closed_at_unix_ms: i64,
    ) -> bool {
        let Some(admission) = self.workspace_write_admission() else {
            return false;
        };
        let mut request = ModelRequest::from(ModelEdit::ChangeView {
            scope: close.scope.clone(),
            expected_revision: close.revision,
            operation: close.operation.as_uuid(),
            change: close.change.clone(),
        });
        request.placement_close = close.placement.clone().map(|pane| (close.registry, pane));
        request.close_committed_at = Some(
            std::time::UNIX_EPOCH
                + Duration::from_millis(closed_at_unix_ms.try_into().unwrap_or(0)),
        );
        self.publish_model_request(&admission, request)
    }

    fn publish_model_request(
        &mut self,
        admission: &WorkspaceWriteAdmission,
        request: ModelRequest,
    ) -> bool {
        let edit = &request.edit;
        #[cfg(test)]
        super::reconcile_oracle::published();
        let source_operation = self.capture_view_update_source(edit);
        let navigation = matches!(
            edit,
            ModelEdit::ReorderNavigation { .. }
                | ModelEdit::ResetNavigation { .. }
                | ModelEdit::ReorderProjects { .. }
        );
        let retitle = match edit {
            ModelEdit::RetitleChannel { id, title } => Some((*id, !title.is_empty())),
            _ => None,
        };
        #[cfg(feature = "development")]
        if terminal_creation_fixture::terminal_insert(&request.edit).is_some()
            && terminal_creation_fixture::take(terminal_creation_fixture::UNQUEUED)
        {
            tracing::info!(target: "cagents::workspace_projection", "Native fixture left a terminal Insert unqueued");
            // Queue just the observer echo so it arrives after the UI has
            // recorded the Insert that was not queued.
            let _ = self.workspace_model_tx.enqueue(
                admission,
                ModelRequest {
                    fixture_unchanged_edge: true,
                    ..request
                },
            );
            return false;
        }
        let seed = match &request.edit {
            ModelEdit::SeedView { scope, .. } => {
                Some((scope.clone(), request.seed_attempt.unwrap()))
            }
            _ => None,
        };
        if let Some((scope, attempt)) = &seed {
            self.shared_views
                .seed_attempts
                .insert(scope.clone(), *attempt);
        }
        let reopen = if let ModelEdit::ReopenProject { repository, .. } = edit {
            let Some(reopen) = request.reopen.as_ref() else {
                return false;
            };
            request
                .device_project_pick
                .is_none()
                .then(|| (repository.clone(), Arc::clone(reopen)))
        } else {
            None
        };
        if let Err(error) = self.workspace_model_tx.enqueue(admission, request) {
            if let Some(operation) = source_operation {
                self.forget_unqueued_view_update(operation);
            }
            if let Some((scope, attempt)) = seed {
                self.refuse_view_seed(
                    scope,
                    attempt,
                    "The workspace connection is unavailable".into(),
                );
            }
            tracing::debug!(%error, "a shared workspace model edit was not queued");
            if navigation {
                self.status = Some(TransientNotice::warning(
                    "Could not save the sidebar order; try again once the selected device is connected",
                ));
            }
            if let Some((id, _)) = retitle {
                self.note_channel_retitle_unqueued(id);
            }
            return false;
        }
        if let Some((repository, reopen)) = reopen
            && let Some(previous) = self.project_ui.published_reopens.insert(repository, reopen)
        {
            previous.cancelled.cancel();
        }
        if let Some((id, gives_name)) = retitle {
            self.note_channel_retitle_queued(id, gives_name);
        }
        true
    }
}

/// Whether `checkout` still claims to be one of `repository`'s linked
/// worktrees, though the two no longer name each other: its `.git` file points
/// into the repository's worktrees, or it has a `.git` the repository still
/// records. A folder with no `.git` claims nothing, whatever Git remembers of
/// a worktree once there.
fn claims_worktree(repository: &Path, checkout: &Path) -> bool {
    let marker = checkout.join(".git");
    if std::fs::symlink_metadata(&marker).is_err() {
        return false;
    }
    crate::workspace_model::registered_linked_worktree(repository, checkout).is_some()
        || std::fs::read_to_string(&marker)
            .ok()
            .and_then(|text| {
                // Git may write the pointer relative to the checkout, and the
                // repository here is canonical, so compare resolved paths.
                let gitdir = text.lines().next()?.strip_prefix("gitdir: ")?.trim_end();
                crate::project_location::canonicalize_with_missing_tail(&checkout.join(gitdir)).ok()
            })
            .is_some_and(|gitdir| gitdir.starts_with(repository.join("worktrees")))
}

/// Inspect model edits in fixtures without coupling their assertions to local
/// publisher correlation metadata. The real request still enters the same queue.
#[cfg(test)]
pub(in crate::app) struct TestModelRequests(async_channel::Receiver<ModelRequest>);

#[cfg(test)]
impl TestModelRequests {
    pub(in crate::app) fn try_recv(&self) -> Result<ModelEdit, async_channel::TryRecvError> {
        self.try_recv_request().map(|request| request.edit)
    }

    pub(in crate::app) fn try_recv_request(
        &self,
    ) -> Result<ModelRequest, async_channel::TryRecvError> {
        self.0.try_recv()
    }
}

#[cfg(test)]
pub(in crate::app) fn test_model_channel() -> (ModelPublisher, TestModelRequests) {
    let (sender, requests) = model_channel();
    (sender, TestModelRequests(requests))
}

#[cfg(all(test, target_os = "linux"))]
mod endpoint_tests;
#[cfg(test)]
pub(super) mod test_server;
#[cfg(test)]
pub(super) mod tests;
