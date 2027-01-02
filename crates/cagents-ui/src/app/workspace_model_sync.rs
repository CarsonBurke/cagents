//! Mirrors the daemon's shared sidebar model into this window's own store.
//!
//! The daemon owns shared membership and descriptors; this window retains its
//! local presentation and pending intentions. One thread watches the model
//! and hosted terminal inventory, and another publishes this window's mutations. Neither runs on the UI
//! thread, because a redraw must not wait on a daemon that may not be running.

use super::*;
use super::{
    channel_ui::Removal,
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
    /// The registry's disk had no room for it, and the window knows.
    waits_for_space: bool,
    peer_presentation_retry: bool,
    /// This `CreateChannel` asks which channel takes panes the window holds
    /// outside any channel. The daemon applies it only when it has none.
    pub(super) strip_channel: bool,
    /// What the person loses if the window closes before this is answered.
    unsent: Option<Arc<unsent_changes::UnsentChange>>,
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
            waits_for_space: false,
            peer_presentation_retry: false,
            strip_channel: false,
            unsent: None,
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

pub(super) struct ModelPublisher {
    requests: async_channel::Sender<ModelRequest>,
    unsent: unsent_changes::UnsentChanges,
}

impl ModelPublisher {
    fn enqueue(
        &mut self,
        _admission: &WorkspaceWriteAdmission,
        request: ModelRequest,
    ) -> Result<(), String> {
        let unsent = request.unsent.as_ref().map(Arc::downgrade);
        self.requests
            .try_send(request)
            .map_err(|error| error.to_string())?;
        if let Some(change) = unsent {
            self.unsent.queued(change);
        }
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.requests.len()
    }
}

pub(super) fn model_channel() -> (ModelPublisher, async_channel::Receiver<ModelRequest>) {
    let (sender, requests) = async_channel::unbounded();
    let publisher = ModelPublisher {
        requests: sender,
        unsent: Default::default(),
    };
    (publisher, requests)
}

/// Why a pane change that [`may_resend`] no longer allows is refused.
const PANE_CHANGE_WAITED_TOO_LONG: &str =
    "The pane change waited too long for the background service to be resent";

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
    /// Whether this window's next change waits for room on the registry's
    /// disk. It and those behind it are kept, and asked again.
    DiskFull(bool),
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
    /// A definitive refusal to delete a channel, with the registry's reason.
    /// The window keeps the channel until its deletion is answered.
    DeletionRefused {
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
    /// The daemon's answer to `request`, which asked for the channel that
    /// takes a checkout's panes from outside any channel. The model that
    /// holds it was sent just before. `None` when the daemon refused, or
    /// predates the question; the window then makes one itself.
    StripChannelAnswered {
        request: ChannelId,
        channel: Option<ChannelId>,
    },
    SavedCheckoutRefused {
        channel: ChannelId,
        attempt: uuid::Uuid,
        refusal: CheckoutRefusal,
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
/// its refusal) is the news. A Git project stays one there, so a folder that
/// lost its repository has no news either.
fn holds_project(model: &WorkspaceModel, repository: &Path, name: &str, kind: ProjectKind) -> bool {
    model.identity != NO_REGISTRY
        && model.project(repository).is_some_and(|held| {
            held.name == name && (held.kind == kind || held.kind == ProjectKind::Git)
        })
}

/// The name every window shows for this project, where this one shows another.
/// A release or a read that couldn't find the checkout of a separate Git
/// directory names that directory instead, which doesn't replace the checkout's
/// name here.
fn shared_project_name<'a>(project: &SidebarProject, shared: &'a ModelProject) -> Option<&'a str> {
    use crate::workspace_model::repository_display_name;
    let names_git_directory = || {
        project.primary.as_deref().is_some_and(|checkout| {
            project.name == repository_display_name(&project.repository, Some(checkout))
                && shared.name == repository_display_name(&shared.repository, None)
        })
    };
    (project.repository == shared.repository
        && project.name != shared.name
        && !names_git_directory())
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
    /// Whether the enclosing `update()` will run `Projection::Full` right
    /// after this run returns, so `reconcile_workspace_model_in` can skip its
    /// own `sync_chrome()`.
    defer_chrome: bool,
    /// Whether no further updates remain in this run before `Projection::Full`,
    /// so `reconcile_workspace_model_in` can also skip its own
    /// `refresh_sidebar_channels()` unless leaving an internal channel.
    defer_sidebar: bool,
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
        ControlError::NotSent(error) => daemon_connection_ended(error),
        ControlError::ConnectionClosed => true,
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
                tracing::debug!(%error, "background service window observation ended");
            }
            Err(ObserveFailure::Connection(error)) => {
                tracing::debug!(%error, "background service window observation ended");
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
            tracing::debug!(%error, "background service terminal inventory watch refused");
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
                    tracing::debug!(%message, "background service workspace watch refused");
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

/// Tells the window that a change stopped waiting for room on the disk, once
/// it is settled in whichever way.
struct SpaceWait<'a> {
    updates: &'a async_channel::Sender<ModelUpdate>,
    ends: bool,
}

impl Drop for SpaceWait<'_> {
    fn drop(&mut self) {
        if self.ends {
            let _ = self.updates.send_blocking(ModelUpdate::DiskFull(false));
        }
    }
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
        let mut wait = SpaceWait {
            updates,
            ends: request.waits_for_space,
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
                    PANE_CHANGE_WAITED_TOO_LONG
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
                error: "Your projects changed before the pane could be removed".into(),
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
            wait.ends = false;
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
                let disk_full = matches!(
                    &error,
                    ControlError::Remote { message, .. }
                        if crate::terminal_ipc::says_disk_is_full(message)
                );
                // A refusal is final: the registry rejected the edit itself, so
                // resending it to a fresh connection would be refused
                // identically and retrying would never stop.
                if matches!(
                    &error,
                    ControlError::Remote {
                        retryable: false,
                        ..
                    }
                ) || (disk_full && publication.device_project_pick.is_some())
                {
                    // The dialog that opens a device's project waits for
                    // this answer, and says it.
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
                    if let ModelEdit::CreateChannel {
                        id,
                        repository,
                        checkout,
                        ..
                    } = &request
                    {
                        let update = match saved_checkout_attempt {
                            _ if publication.strip_channel => ModelUpdate::StripChannelAnswered {
                                request: *id,
                                channel: None,
                            },
                            Some(attempt) => ModelUpdate::SavedCheckoutRefused {
                                channel: *id,
                                attempt,
                                refusal: checkout_refusal(
                                    repository,
                                    checkout.as_deref(),
                                    error.to_string(),
                                ),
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
                    if let (ModelEdit::DeleteChannel { id }, ControlError::Remote { message, .. }) =
                        (&request, &error)
                    {
                        // The window keeps the channel until this answer.
                        let _ = updates.send_blocking(ModelUpdate::DeletionRefused {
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
                wait.ends = false;
                if disk_full && !publication.waits_for_space {
                    let _ = updates.send_blocking(ModelUpdate::DiskFull(true));
                    if let Some((unsent, _)) = pending {
                        unsent.waits_for_space = true;
                    }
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
    if publication.strip_channel {
        return send_strip_channel(client, request, updates);
    }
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

/// Asks the daemon for the channel `edit` would create, and hands the window
/// the model that holds it before the answer. Asking again after a lost
/// connection finds the channel the first request made.
fn send_strip_channel(
    client: &mut ControlClient,
    edit: ModelEdit,
    updates: &async_channel::Sender<ModelUpdate>,
) -> Result<(), ControlError> {
    let ModelEdit::CreateChannel {
        id,
        repository,
        title,
        checkout,
        ..
    } = edit
    else {
        unreachable!("only a channel's creation asks for a checkout's channel");
    };
    let answer = client.checkout_channel(crate::terminal::ipc::named::CheckoutChannel {
        id,
        repository,
        checkout,
        title,
    })?;
    if answer.is_some() {
        let model = client.read_workspace_model()?;
        let _ = updates.send_blocking(ModelUpdate::Read(model));
    }
    let _ = updates.send_blocking(ModelUpdate::StripChannelAnswered {
        request: id,
        channel: answer.map(|answer| answer.channel),
    });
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
        Some(view) => view.change_source_conflicts(change),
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

mod app_sync;
mod unsent_changes;
pub(super) use unsent_changes::{CLOSE_TO_UPDATE, LeavingBy};

/// Why `checkout` was refused with `error`, by what is at its path now. A
/// missing worktree is accepted, so what is refused there is something else
/// in its place, unless it still claims to be this worktree. Another device's
/// files can't be looked at from here.
fn checkout_refusal(repository: &Path, checkout: Option<&Path>, error: String) -> CheckoutRefusal {
    let found = checkout.filter(|checkout| {
        !crate::device::is_remote() && std::fs::symlink_metadata(checkout).is_ok()
    });
    match found {
        Some(checkout) if !claims_worktree(repository, checkout) => CheckoutRefusal::Occupied,
        _ => CheckoutRefusal::Failed {
            error,
            present: found.is_some(),
        },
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
            .is_some_and(|gitdir| {
                gitdir.starts_with(
                    crate::project_location::common_directory(repository).join("worktrees"),
                )
            })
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
