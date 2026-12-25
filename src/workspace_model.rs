//! The half of the sidebar model that every window agrees on.
//!
//! The daemon owns projects, channels and their ordered pane descriptors.
//! Windows project the same live sessions while retaining independent focus,
//! viewport, runtime residency and unsaved drafts.
//!
//! [`ChannelId`] is reused rather than redefined here. `src/model.rs` is
//! declared ungated in `src/lib.rs`, so the CLI, the daemon and the UI already
//! resolve it in every build lane; moving the id types into this module or
//! re-exporting them would give one identity two spellings for no gain.

pub mod arrange;
pub mod delta;
pub mod metadata;
pub mod registry_copy;
pub mod removal;
pub mod views;

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::model::{ChannelId, ProjectKind};

/// The rank a channel carries before the registry has answered.
///
/// A window mints a channel's id itself and shows it immediately, so the rank
/// the registry assigns cannot be waited for without blocking a redraw on the
/// daemon. Ranking such a channel above every ranked one is the honest guess:
/// it was created a moment ago, so it is the newest thing the user has, and
/// when the registry's answer arrives it is the highest real rank anyway.
pub const PENDING_ORDINAL: u32 = u32::MAX;

/// One channel as one registry created it. A channel's id outlives a registry
/// reset, and the registry ranks every channel it creates once, so the three
/// together name exactly the channel a window saw, never a later one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ChannelIncarnation {
    pub registry: Uuid,
    pub channel: ChannelId,
    pub creation_ordinal: u32,
}

impl ChannelIncarnation {
    /// Whether the registry has answered for this channel: a window's own
    /// optimistic channel has no rank and a registry-less window no identity.
    pub fn is_confirmed(self) -> bool {
        !self.registry.is_nil()
            && !self.channel.as_uuid().is_nil()
            && self.creation_ordinal != PENDING_ORDINAL
    }
}

/// A project as every window agrees on it.
///
/// The canonical repository path is the key because a [`crate::model::ProjectId`]
/// is minted per window and re-keying one would cascade through the `worktrees`
/// foreign key. A path is the real identity of a project and needs no migration.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelProject {
    pub repository: PathBuf,
    pub name: String,
    #[serde(default)]
    pub kind: ProjectKind,
    /// Creation rank, assigned by the registry: strictly increasing, never
    /// reused.
    pub ordinal: u32,
}

/// Shared channel metadata. Ordered pane descriptors live in [`views::View`];
/// the active channel and focused pane remain local to each client.
///
/// A client from before [`CHANNEL_CHECKOUT`] is sent a channel without its
/// checkout, and one from before [`INTERNAL_CHANNELS`] without its mark: see
/// the [`Serialize`] implementation below.
///
/// [`CHANNEL_CHECKOUT`]: crate::terminal_ipc::CHANNEL_CHECKOUT
/// [`INTERNAL_CHANNELS`]: crate::terminal_ipc::INTERNAL_CHANNELS
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(remote = "Self")]
pub struct ModelChannel {
    pub id: ChannelId,
    pub repository: PathBuf,
    pub title: String,
    #[serde(default)]
    pub title_source: crate::model::ChannelTitleSource,
    /// Creation rank, assigned by the registry: strictly increasing, never
    /// reused, and therefore stable across a window restart.
    ///
    /// The registry assigns it rather than the client so two windows creating a
    /// channel at the same moment cannot mint the same rank. The sidebar renders
    /// a project's channels by descending rank, so the newest sits on top.
    pub ordinal: u32,
    /// The linked worktree the channel works in, where its new panes start.
    /// `None` is the project's main checkout, which is what every channel
    /// created before channels had a checkout works in.
    ///
    /// Fixed when the channel is created. If present on disk, it must be a
    /// worktree of [`Self::repository`]. A recorded path can outlive its worktree.
    #[serde(default)]
    pub checkout: Option<PathBuf>,
    /// Whether the daemon keeps this channel for an automation's own
    /// sessions, such as the Permission reviewer's. The person never works
    /// in it, so windows leave it out of every list of channels. Derived by
    /// the daemon from the agents placed in the channel; never edited.
    #[serde(default)]
    pub internal: bool,
    /// The name an agent gave the channel, kept apart from the person's so
    /// each ranks as who gave it. [`Self::title`] shows it, as
    /// [`ChannelTitleSource::Agent`], unless the person named the channel;
    /// clearing the person's name shows it again. Appended in
    /// [`AGENT_NAMES`].
    ///
    /// [`ChannelTitleSource::Agent`]: crate::model::ChannelTitleSource::Agent
    /// [`AGENT_NAMES`]: crate::terminal_ipc::AGENT_NAMES
    #[serde(default, deserialize_with = "agent_title")]
    pub agent_title: Option<String>,
}

/// Reads an agent's name, which a source from before
/// [`AGENT_NAMES`](crate::terminal_ipc::AGENT_NAMES) never encodes.
pub(crate) fn agent_title<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    if crate::terminal_ipc::decoding_before(crate::terminal_ipc::AGENT_NAMES) {
        return Ok(None);
    }
    Option::deserialize(deserializer)
}

impl ModelChannel {
    /// A channel as `CreateChannel` makes it, before the registry ranks it.
    /// A title from an agent is the agent's name, under which the channel
    /// still awaits its conversation's first title.
    pub fn created(
        id: ChannelId,
        repository: PathBuf,
        title: String,
        title_source: crate::model::ChannelTitleSource,
        checkout: Option<PathBuf>,
    ) -> Self {
        let mut channel = Self {
            id,
            repository,
            title: String::new(),
            title_source,
            ordinal: PENDING_ORDINAL,
            checkout,
            internal: false,
            agent_title: None,
        };
        if title_source == crate::model::ChannelTitleSource::Agent {
            channel.title_source = crate::model::ChannelTitleSource::Manual;
            channel.set_agent_title((!title.is_empty()).then_some(title));
        } else {
            channel.title = title;
        }
        channel
    }

    /// Applies the person's name, or with an empty one removes it, which
    /// shows an agent's name again if one gave the channel a name.
    pub fn retitle(&mut self, title: String) {
        match &self.agent_title {
            Some(agent) if title.is_empty() => {
                self.title = agent.clone();
                self.title_source = crate::model::ChannelTitleSource::Agent;
            }
            _ => {
                self.title = title;
                self.title_source = crate::model::ChannelTitleSource::Manual;
            }
        }
    }

    /// Applies the name an agent gave the channel, or with `None` removes
    /// it, as the registry does. A person's name stays shown over it; an
    /// agent's name the channel showed gives way to the conversation's name,
    /// which only the registry knows and sends with the change.
    pub fn set_agent_title(&mut self, title: Option<String>) {
        let shown_by_person =
            self.title_source == crate::model::ChannelTitleSource::Manual && !self.title.is_empty();
        match &title {
            Some(title) if !shown_by_person => {
                self.title = title.clone();
                self.title_source = crate::model::ChannelTitleSource::Agent;
            }
            None if self.title_source == crate::model::ChannelTitleSource::Agent => {
                self.title.clear();
                self.title_source = crate::model::ChannelTitleSource::Manual;
            }
            _ => {}
        }
        self.agent_title = title;
    }
}

/// As derived, except that a client from before channels had a checkout is
/// sent the fields it decodes, in its positional order.
impl Serialize for ModelChannel {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if !crate::terminal_ipc::encoding_before(crate::terminal_ipc::INTERNAL_CHANNELS) {
            if !crate::terminal_ipc::encoding_before(crate::terminal_ipc::AGENT_NAMES) {
                return Self::serialize(self, serializer);
            }
            #[derive(Serialize)]
            #[serde(rename = "ModelChannel")]
            struct BeforeAgentNames<'a> {
                id: ChannelId,
                repository: &'a Path,
                title: &'a str,
                title_source: crate::model::ChannelTitleSource,
                ordinal: u32,
                checkout: &'a Option<PathBuf>,
                internal: bool,
            }
            return BeforeAgentNames {
                id: self.id,
                repository: &self.repository,
                title: &self.title,
                title_source: self.title_source,
                ordinal: self.ordinal,
                checkout: &self.checkout,
                internal: self.internal,
            }
            .serialize(serializer);
        }
        if !crate::terminal_ipc::encoding_before(crate::terminal_ipc::CHANNEL_CHECKOUT) {
            #[derive(Serialize)]
            #[serde(rename = "ModelChannel")]
            struct BeforeInternal<'a> {
                id: ChannelId,
                repository: &'a Path,
                title: &'a str,
                title_source: crate::model::ChannelTitleSource,
                ordinal: u32,
                checkout: &'a Option<PathBuf>,
            }
            return BeforeInternal {
                id: self.id,
                repository: &self.repository,
                title: &self.title,
                title_source: self.title_source,
                ordinal: self.ordinal,
                checkout: &self.checkout,
            }
            .serialize(serializer);
        }
        #[derive(Serialize)]
        #[serde(rename = "ModelChannel")]
        struct Before<'a> {
            id: ChannelId,
            repository: &'a Path,
            title: &'a str,
            title_source: crate::model::ChannelTitleSource,
            ordinal: u32,
        }
        Before {
            id: self.id,
            repository: &self.repository,
            title: &self.title,
            title_source: self.title_source,
            ordinal: self.ordinal,
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for ModelChannel {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::deserialize(deserializer)
    }
}

/// Reads a created channel's checkout, which a CLI from before
/// [`CHANNEL_CHECKOUT`] never sends: its channel works in the main checkout.
/// Nothing is read for such a client, so the rest of its frame keeps its
/// positions (see `terminal_ipc::decoding_from`).
///
/// [`CHANNEL_CHECKOUT`]: crate::terminal_ipc::CHANNEL_CHECKOUT
fn created_checkout<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<PathBuf>, D::Error> {
    if crate::terminal_ipc::decoding_before(crate::terminal_ipc::CHANNEL_CHECKOUT) {
        return Ok(None);
    }
    Option::deserialize(deserializer)
}

/// Where a `MovePane` request puts a pane: a channel of any open project. The
/// pane keeps working in its own checkout wherever it is shown.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PaneDestination {
    Channel(ChannelId),
    /// A channel made for this move in the project the pane is shown in, or
    /// for a conversation no saved pane shows, the project it works in;
    /// titled by the caller. The id is minted by the client, as
    /// `CreateChannel`'s is, so a resent request names the same channel.
    NewChannel {
        id: ChannelId,
        title: String,
    },
    /// A channel made for this move in `repository`, an open project's key,
    /// as `NewChannel` makes one in the pane's. Appended in
    /// [`CROSS_PROJECT_PANE_MOVES`]; an older daemon cannot read it.
    ///
    /// [`CROSS_PROJECT_PANE_MOVES`]: crate::terminal_ipc::CROSS_PROJECT_PANE_MOVES
    NewChannelInProject {
        id: ChannelId,
        title: String,
        repository: PathBuf,
    },
}

/// What a `MovePane` request did.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PaneMove {
    /// The pane as it now is, in `channel`.
    pub pane: views::Pane,
    /// Where the pane was before; `channel`'s own scope when it was already
    /// there and nothing moved, and the checkout it works in when the move
    /// gave a live conversation no saved pane showed a new one.
    pub from: views::Scope,
    pub channel: ModelChannel,
    /// The request made `channel`.
    pub created: bool,
    /// The model sequence that includes the move.
    pub sequence: u64,
    /// The request inserted a pane for a previously unshown chat.
    #[serde(
        default,
        skip_serializing_if = "crate::terminal_ipc::before_resumed_pane_moves"
    )]
    pub opened: bool,
}

/// What an `OpenFile` request opens: a file in an editor pane of a channel,
/// shown at a line. Appended in
/// [`FILE_OPENS`](crate::terminal_ipc::FILE_OPENS).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileOpen {
    /// The file, absolute. The daemon opens it only where its real path,
    /// past any symbolic link, lies in a checkout of the channel's project:
    /// its main checkout or one of its worktrees.
    pub path: PathBuf,
    /// The line to show, counted from 1.
    pub line: Option<u32>,
    /// The channel to open it in; `None` is the one showing the caller's
    /// own pane.
    pub channel: Option<ChannelId>,
}

/// What an `OpenFile` request did.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FileOpened {
    /// The editor pane showing the file, as it now is.
    pub pane: views::Pane,
    /// The channel the pane is in.
    pub channel: ModelChannel,
    /// The file, relative to the checkout holding it, which the pane shows.
    pub path: PathBuf,
    /// The request opened a new pane, rather than showing the line in an
    /// editor pane that already showed the file.
    pub opened: bool,
    /// The model sequence that includes the change.
    pub sequence: u64,
}

/// What a `Rename` request names. `None` names the calling agent session's
/// own pane, or the channel that shows it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RenameTarget {
    Pane(Option<crate::model::CardId>),
    Channel(Option<ChannelId>),
}

/// What a `Rename` request did. A person's connection gives the person's
/// name; an agent's gives the agent's, which shows only while the person
/// has given none.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Renamed {
    /// The pane as it now is, when a pane was named.
    pub pane: Option<views::Pane>,
    /// The channel as it now is, when a channel was named.
    pub channel: Option<ModelChannel>,
    /// The name is the agent's rather than the person's.
    pub by_agent: bool,
    /// The model sequence that includes the change.
    pub sequence: u64,
}

mod conversation_titles;
pub use conversation_titles::{
    ChatNames, NEW_CHAT, UNNAMED_CONVERSATION, channel_title, channel_title_from_prompt,
    channel_title_from_prompt_with_images, image_placeholder_prompt, is_unnamed_chat, names_task,
    request_title, request_title_with_images, title_from_next_request,
};

/// The identity of a registry that has never been created.
///
/// A window compares the identity it recorded against the one the model carries
/// to decide whether it has ever shared anything with *this* registry. The nil
/// identity can only come from a [`WorkspaceModel::default`], never from a real
/// registry, and it matches no recorded identity - so it takes the safe branch,
/// where nothing local counts as shared and therefore nothing is retired.
pub const NO_REGISTRY: Uuid = Uuid::nil();

/// How a daemon that could not open its shared-model store refuses a request
/// for the model. Clients compare it to tell a daemon without a registry from
/// one whose registry failed a single read.
pub const REGISTRY_UNAVAILABLE: &str = "the shared workspace model store is unavailable";
pub const WORKSPACE_WRITER_UNAVAILABLE: &str = "The workspace model writer is unavailable";
/// Why the daemon refuses to start an agent whose project is closed. The app
/// recognizes it by these words (see [`refused_for_closed_project`]), and
/// daemons of other versions say them too, so they stay as they are.
pub const TARGET_PROJECT_NOT_OPEN: &str = "The target project is not open";

/// Whether `message`, a refused start's, gives [`TARGET_PROJECT_NOT_OPEN`] as
/// its reason. The client may first say what did not reopen, in sentences of
/// its own.
pub fn refused_for_closed_project(message: &str) -> bool {
    message
        .strip_suffix(TARGET_PROJECT_NOT_OPEN)
        .is_some_and(|before| before.is_empty() || before.ends_with(". "))
}

/// An observer can repeat its rejected watch on this connection for a read-only snapshot.
pub const REOPENING_WATCH_AVAILABLE: &str =
    "The replacement is reopening the shared workspace and can serve a read-only observation";

/// Stable identities in a project's manually arranged navigation list.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum NavigationItem {
    Worktree(PathBuf),
    Channel(ChannelId),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NavigationOrder {
    pub repository: PathBuf,
    pub items: Vec<NavigationItem>,
}

/// Complete a saved mixed order using the same placement as the sidebar:
/// newly discovered channels precede saved destinations; new worktrees follow.
/// Existing destinations retain their relative order before an explicit move.
pub fn merge_navigation_fallback(items: &mut Vec<NavigationItem>, fallback: &[NavigationItem]) {
    let mut known = std::collections::HashSet::new();
    items.retain(|item| known.insert(item.clone()));
    let mut channels = Vec::new();
    let mut worktrees = Vec::new();
    for item in fallback {
        if known.insert(item.clone()) {
            match item {
                NavigationItem::Channel(_) => channels.push(item.clone()),
                NavigationItem::Worktree(_) => worktrees.push(item.clone()),
            }
        }
    }
    items.splice(0..0, channels);
    items.extend(worktrees);
}

/// Moves `source` to just before `before`, or to the end. Whether anything
/// moved: an unknown `source` or `before` moves nothing.
pub fn reorder_navigation<T: PartialEq>(
    items: &mut Vec<T>,
    source: &T,
    before: Option<&T>,
) -> bool {
    let Some(from) = items.iter().position(|item| item == source) else {
        return false;
    };
    let target = match before {
        Some(item) => match items.iter().position(|candidate| candidate == item) {
            Some(index) => index,
            None => return false,
        },
        None => items.len(),
    };
    let to = target.saturating_sub(usize::from(from < target));
    if from == to {
        return false;
    }
    let item = items.remove(from);
    items.insert(to, item);
    true
}

/// Moves a project in the shared project order, as
/// [`ModelEdit::ReorderProjects`] does: an empty order starts from the order
/// the window showed, and a project the order does not hold yet joins it where
/// the window showed it, after every ordered one. Whether the project moved;
/// when it didn't, the order is left exactly as it was.
pub fn reorder_projects(
    order: &mut Vec<PathBuf>,
    source: &Path,
    before: Option<&Path>,
    fallback: &[PathBuf],
) -> bool {
    let held = order.clone();
    let mut known = std::collections::HashSet::new();
    order.retain(|repository| known.insert(repository.clone()));
    for repository in fallback {
        if known.insert(repository.clone()) {
            order.push(repository.clone());
        }
    }
    let source = source.to_path_buf();
    let before = before.map(Path::to_path_buf);
    if !reorder_navigation(order, &source, before.as_ref()) {
        // A move that moves nothing arranges nothing either, so an order
        // nobody arranged stays automatic.
        *order = held;
        return false;
    }
    true
}

/// The project order after a project order edit, given which projects are
/// open, or `None` when the edit leaves the order as it is. The registry and
/// every window fold an edit through this one rule.
///
/// A project a stale window names that is no longer open is left out rather
/// than refusing the edit: the window showed it a moment ago, and the projects
/// it did order still move. A move of a project that isn't open, or before
/// one, moves nothing.
pub fn project_order_after(
    held: &[PathBuf],
    edit: &ModelEdit,
    is_open: impl Fn(&Path) -> bool,
) -> Option<Vec<PathBuf>> {
    let open_only = |paths: &[PathBuf]| {
        paths
            .iter()
            .filter(|path| is_open(path))
            .cloned()
            .collect::<Vec<_>>()
    };
    let order = match edit {
        ModelEdit::ReorderProjects {
            source,
            before,
            fallback,
        } => {
            if !is_open(source) || before.as_deref().is_some_and(|before| !is_open(before)) {
                return None;
            }
            let mut order = open_only(held);
            if !reorder_projects(&mut order, source, before.as_deref(), &open_only(fallback)) {
                return None;
            }
            order
        }
        ModelEdit::SeedProjectOrder { order: seed } => {
            if !held.is_empty() {
                return None;
            }
            let mut known = std::collections::HashSet::new();
            let mut order = open_only(seed);
            order.retain(|repository| known.insert(repository.clone()));
            order
        }
        _ => return None,
    };
    (order != held).then_some(order)
}

/// The shared sidebar model as the registry currently holds it.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct WorkspaceModel {
    /// Minted when the registry's store is first created and durable from then
    /// on.
    ///
    /// A window records the identity it last reconciled against, which is the
    /// only way to tell "the registry I have been talking to" from a replaced
    /// daemon or a wiped data directory. Without it, an empty model is
    /// indistinguishable from a registry that deliberately holds nothing, and a
    /// window would retire channels - tombstoning the cards inside them - on the
    /// strength of silence that carries no information.
    pub identity: Uuid,
    /// Monotonic, bumped by every applied edit. An edit that changes nothing
    /// does not bump it, so a watcher can tell a real edge from a no-op.
    pub sequence: u64,
    #[serde(default)]
    pub navigation_orders: Vec<NavigationOrder>,
    pub projects: Vec<ModelProject>,
    pub channels: Vec<ModelChannel>,
    #[serde(default)]
    pub views: Vec<views::View>,
    /// Explicit removals survive a missed watch edge and a window restart.
    /// Reopening the repository clears its tombstone.
    #[serde(default)]
    pub closed_projects: Vec<PathBuf>,
    /// Durable execution sessions, adopted into their explicitly owned channel.
    #[serde(default)]
    pub agents: Vec<crate::agent_execution::Agent>,
    /// The order every window lists its projects in, by repository key, once
    /// someone arranged them; empty until then. A project it does not hold is
    /// listed after every one it does: see [`Self::projects_in_order`].
    ///
    /// A client from before [`PROJECT_ORDER`] is sent the model without it.
    ///
    /// [`PROJECT_ORDER`]: crate::terminal_ipc::PROJECT_ORDER
    #[serde(
        default,
        skip_serializing_if = "crate::terminal_ipc::before_project_order",
        deserialize_with = "deserialize_project_order"
    )]
    pub project_order: Vec<PathBuf>,
    /// Every browser pane an agent session opened that is still open, in the
    /// order they opened, with who controls it: see [`crate::browser_agent`].
    /// A pane the person opened has none. The window labels these panes and
    /// gives each lineage its own browser profile.
    ///
    /// A client from before [`BROWSER_AGENTS`] is sent the model without it.
    ///
    /// [`BROWSER_AGENTS`]: crate::terminal_ipc::BROWSER_AGENTS
    #[serde(
        default,
        skip_serializing_if = "crate::terminal_ipc::before_browser_agents",
        deserialize_with = "deserialize_browser_agents"
    )]
    pub browser_agents: Vec<crate::browser_agent::BrowserAgent>,
}

/// The registry and the newest observation that showed one project closed.
/// A later sequence from an unrelated project cannot renew this evidence.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectCloseObservation {
    pub registry: Uuid,
    pub through: u64,
}

fn deserialize_browser_agents<'de, D>(
    deserializer: D,
) -> Result<Vec<crate::browser_agent::BrowserAgent>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    if crate::terminal_ipc::decoding_before(crate::terminal_ipc::BROWSER_AGENTS) {
        return Ok(Vec::new());
    }
    Vec::deserialize(deserializer)
}

fn deserialize_project_order<'de, D>(deserializer: D) -> Result<Vec<PathBuf>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    if crate::terminal_ipc::decoding_before(crate::terminal_ipc::PROJECT_ORDER) {
        return Ok(Vec::new());
    }
    Vec::deserialize(deserializer)
}

/// Where a project is listed: its place in the shared order, then, for one the
/// order does not hold, its repository path. Every window and the CLI list
/// projects by this key, so they agree.
pub fn project_rank<'a>(order: &[PathBuf], repository: &'a Path) -> (usize, &'a Path) {
    (
        order
            .iter()
            .position(|held| held == repository)
            .unwrap_or(usize::MAX),
        repository,
    )
}

impl WorkspaceModel {
    /// A trusted shared projection can hand an unsent draft to the exact
    /// successor committed for this card. Descriptor similarity by itself
    /// cannot establish that custody.
    pub fn chat_pane_keeps_draft(
        &self,
        pane: crate::model::CardId,
        previous: &crate::chat::Session,
        current: &crate::chat::Session,
    ) -> bool {
        previous.id != current.id
            && previous.launch.provider == current.launch.provider
            && previous.launch.recipe.working_directory == current.launch.recipe.working_directory
            && previous
                .launch
                .session_id
                .as_ref()
                .filter(|thread| !thread.is_empty())
                .is_none_or(|thread| Some(thread) == current.launch.session_id.as_ref())
            && self.views.iter().any(|view| {
                view.chat_pane_successions
                    .contains(&views::ChatPaneSuccession {
                        pane,
                        previous: previous.id,
                        current: current.id,
                    })
            })
    }

    pub fn project(&self, repository: &Path) -> Option<&ModelProject> {
        self.projects
            .iter()
            .find(|project| project.repository == repository)
    }

    /// Channel membership for a stored key, using the same spelling as the registry.
    pub fn project_channels<'a>(
        &'a self,
        repository: &'a Path,
    ) -> impl Iterator<Item = &'a ModelChannel> {
        self.channels
            .iter()
            .filter(move |channel| channel.repository.as_os_str() == repository.as_os_str())
    }

    /// The projects in the order every window lists them.
    pub fn projects_in_order(&self) -> Vec<&ModelProject> {
        let mut projects = self.projects.iter().collect::<Vec<_>>();
        projects.sort_by(|left, right| {
            project_rank(&self.project_order, &left.repository)
                .cmp(&project_rank(&self.project_order, &right.repository))
        });
        projects
    }

    pub fn channel(&self, id: ChannelId) -> Option<&ModelChannel> {
        self.channels.iter().find(|channel| channel.id == id)
    }

    /// A project's sidebar list as the registry orders it: its saved
    /// navigation order, completed as a window completes it, with the
    /// channels the order doesn't hold yet first, newest first. The
    /// worktrees in it are only those the order saved; a window adds the
    /// others it finds after them.
    pub fn sidebar_navigation(&self, repository: &Path) -> Vec<NavigationItem> {
        let mut newest_first = self
            .project_channels(repository)
            // An automation's own channel isn't the person's to open.
            .filter(|channel| !channel.internal)
            .collect::<Vec<_>>();
        newest_first.sort_by_key(|channel| std::cmp::Reverse(channel.ordinal));
        let fallback = newest_first
            .iter()
            .map(|channel| NavigationItem::Channel(channel.id))
            .collect::<Vec<_>>();
        let mut order = self
            .navigation_orders
            .iter()
            .find(|order| order.repository == repository)
            .map(|order| order.items.clone())
            .unwrap_or_default();
        // A saved channel that was deleted or became internal since shows
        // nowhere.
        order.retain(|item| match item {
            NavigationItem::Channel(_) => fallback.contains(item),
            NavigationItem::Worktree(_) => true,
        });
        merge_navigation_fallback(&mut order, &fallback);
        order
    }

    /// A project's channels in the order its sidebar lists them; see
    /// [`Self::sidebar_navigation`].
    pub fn sidebar_channels(&self, repository: &Path) -> Vec<&ModelChannel> {
        self.sidebar_navigation(repository)
            .into_iter()
            .filter_map(|item| match item {
                NavigationItem::Channel(id) => self.channel(id),
                NavigationItem::Worktree(_) => None,
            })
            .collect()
    }

    /// The view currently displaying this exact agent, independent of its
    /// execution repository and original placement. Old daemons transferred
    /// panes without updating managed placement records.
    ///
    /// Saved pane membership wins, including a move across project displays.
    /// Ambiguous, removed, or replaced panes must not be recreated at the old
    /// placement. An agent not yet published as a pane retains its launch target.
    pub fn agent_view_scope<'a>(
        &'a self,
        agent: &'a crate::agent_execution::Agent,
    ) -> Option<&'a views::Scope> {
        views::ManagedDisplayIndex::new(self).scope(agent)
    }

    /// Folds an observed edge into this cached copy.
    ///
    /// A watcher keeps the model rather than re-reading it for every edge, so an
    /// edge has to be applicable locally. A create's rank is not in the edit -
    /// the registry assigns it - so it lands as [`PENDING_ORDINAL`] until a read
    /// supplies the real one. That is the honest placeholder: the channel was
    /// created a moment ago, so it does outrank everything already ranked.
    pub fn fold(&mut self, sequence: u64, edit: &ModelEdit) {
        self.sequence = sequence;
        match edit {
            ModelEdit::AgentsChanged
            | ModelEdit::SeedView { .. }
            | ModelEdit::ChangeView { .. } => {}
            ModelEdit::OpenProject {
                repository,
                name,
                kind,
            }
            | ModelEdit::ReopenProject {
                repository,
                name,
                kind,
            } => {
                self.closed_projects.retain(|closed| closed != repository);
                match self
                    .projects
                    .iter_mut()
                    .find(|project| project.repository == *repository)
                {
                    Some(project) => project.name = name.clone(),
                    None => self.projects.push(ModelProject {
                        repository: repository.clone(),
                        name: name.clone(),
                        kind: *kind,
                        ordinal: PENDING_ORDINAL,
                    }),
                }
            }
            ModelEdit::CloseProject { repository }
            | ModelEdit::CloseConfirmedProject { repository, .. } => {
                self.navigation_orders
                    .retain(|order| order.repository != *repository);
                self.project_order.retain(|held| held != repository);
                if !self.closed_projects.contains(repository) {
                    self.closed_projects.push(repository.clone());
                }
                self.projects
                    .retain(|project| project.repository != *repository);
                self.channels
                    .retain(|channel| channel.repository != *repository);
            }
            ModelEdit::CreateChannel {
                id,
                repository,
                title,
                title_source,
                checkout,
            } => {
                if self.channel(*id).is_none() {
                    self.channels.push(ModelChannel::created(
                        *id,
                        repository.clone(),
                        title.clone(),
                        *title_source,
                        checkout.clone(),
                    ));
                }
            }
            ModelEdit::ResetNavigation { repository } => {
                self.navigation_orders
                    .retain(|order| order.repository != *repository);
            }
            ModelEdit::ReorderNavigation {
                repository,
                source,
                before,
                fallback,
            } => {
                let index = self
                    .navigation_orders
                    .iter()
                    .position(|order| order.repository == *repository)
                    .unwrap_or_else(|| {
                        self.navigation_orders.push(NavigationOrder {
                            repository: repository.clone(),
                            items: fallback.clone(),
                        });
                        self.navigation_orders.len() - 1
                    });
                let items = &mut self.navigation_orders[index].items;
                merge_navigation_fallback(items, fallback);
                reorder_navigation(items, source, before.as_ref());
            }
            ModelEdit::ReorderProjects { .. } | ModelEdit::SeedProjectOrder { .. } => {
                if let Some(order) = project_order_after(&self.project_order, edit, |repository| {
                    self.project(repository).is_some()
                }) {
                    self.project_order = order;
                }
            }
            ModelEdit::RetitleChannel { id, title } => {
                if let Some(channel) = self.channels.iter_mut().find(|channel| channel.id == *id) {
                    channel.retitle(title.clone());
                }
            }
            ModelEdit::AgentRetitleChannel { id, title } => {
                if let Some(channel) = self.channels.iter_mut().find(|channel| channel.id == *id) {
                    channel.set_agent_title((!title.is_empty()).then(|| title.clone()));
                }
            }
            ModelEdit::SuggestChannelTitle { id, title, source } => {
                if let Some(channel) = self.channels.iter_mut().find(|channel| channel.id == *id)
                    && channel.title_source.accepts(&channel.title, *source)
                {
                    channel.title = title.clone();
                    channel.title_source = *source;
                }
            }
            ModelEdit::SuggestConversationTitle {
                id,
                card,
                expected_revision,
                title,
                source,
            } => {
                let current = self.views.iter().any(|view| {
                    view.scope == views::Scope::Channel(*id)
                        && view.revision == *expected_revision
                        && view.may_name_channel(*card)
                });
                if current
                    && !title.is_empty()
                    && let Some(channel) =
                        self.channels.iter_mut().find(|channel| channel.id == *id)
                    && channel
                        .title_source
                        .accepts_refresh(&channel.title, *source)
                {
                    channel.title = title.clone();
                    channel.title_source = *source;
                }
            }
            // Retirement requires canonical pane evidence, so an optimistic
            // client cannot infer whether it was accepted.
            ModelEdit::RetireEmptyChannel { .. }
            | ModelEdit::RetireUnnamedChannel { .. }
            | ModelEdit::RetiredChannelWorkChanged => {}
            ModelEdit::DeleteChannel { id } => {
                self.channels.retain(|channel| channel.id != *id);
            }
        }
    }
}

/// One mutation of the shared model.
///
/// Every variant is idempotent, because the same edit reaches the registry from
/// a CLI invocation, from the window that made it and - after a reconnect - from
/// a window resynchronising against a registry that already has it.
// Edits are short-lived messages, and boxing `ChangeView`'s change would break dozens of nested `Change::…` patterns.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum ModelEdit {
    /// Upsert by path. A repeat updates the name and keeps the kind and rank.
    OpenProject {
        repository: PathBuf,
        name: String,
        #[serde(default)]
        kind: ProjectKind,
    },
    /// A deliberate user open may clear an earlier explicit removal. Routine
    /// sync upserts cannot, because one may have been queued before the close.
    ReopenProject {
        repository: PathBuf,
        name: String,
        #[serde(default)]
        kind: ProjectKind,
    },
    /// Removes the project and every channel inside it. A project nobody has
    /// open cannot keep channels reachable.
    CloseProject { repository: PathBuf },
    /// Idempotent by id. The id is minted by the client, the rank by the
    /// registry.
    CreateChannel {
        id: ChannelId,
        repository: PathBuf,
        title: String,
        #[serde(default)]
        title_source: crate::model::ChannelTitleSource,
        /// The channel's [`ModelChannel::checkout`].
        #[serde(default, deserialize_with = "created_checkout")]
        checkout: Option<PathBuf>,
    },
    /// Return this project to automatic sidebar ordering.
    ResetNavigation { repository: PathBuf },
    /// Merge a stable-successor move against the current shared order.
    ReorderNavigation {
        repository: PathBuf,
        source: NavigationItem,
        before: Option<NavigationItem>,
        fallback: Vec<NavigationItem>,
    },
    /// A no-op on an unknown id: a retitle racing a delete must not resurrect
    /// what the delete removed.
    RetitleChannel { id: ChannelId, title: String },
    /// Conditional inference never overwrites a manual rename, including a
    /// rename committed by another window while this suggestion was queued.
    SuggestChannelTitle {
        id: ChannelId,
        title: String,
        source: crate::model::ChannelTitleSource,
    },
    /// A no-op on an unknown id, so a second delete of one channel is not an
    /// error for the second window to issue it.
    DeleteChannel { id: ChannelId },
    /// Daemon-only invalidation after a committed execution descriptor change.
    AgentsChanged,
    SeedView {
        scope: views::Scope,
        panes: Vec<views::Pane>,
        closed: Vec<crate::model::CardId>,
    },
    ChangeView {
        scope: views::Scope,
        expected_revision: u64,
        operation: Uuid,
        change: views::Change,
    },
    /// A refresh from the current primary conversation. The daemon checks the
    /// original view revision and primary card in the title-update transaction.
    SuggestConversationTitle {
        id: ChannelId,
        card: crate::model::CardId,
        expected_revision: u64,
        title: String,
        source: crate::model::ChannelTitleSource,
    },
    /// Retired with channel work in protocol 185; the daemon refuses it. It
    /// holds the edit position so later edits keep their tags. Like the
    /// request that carries it, an older CLI's payload is ignored.
    #[serde(rename = "ChannelWorkChanged")]
    RetiredChannelWorkChanged,
    /// Removes an emptied channel when it is still the incarnation the window
    /// saw and its view still holds no pane at the revision the window saw.
    RetireEmptyChannel {
        home: ChannelIncarnation,
        expected_view_revision: u64,
    },
    /// [`ModelEdit::CloseProject`], applied only while the project's channels
    /// are exactly `channels` under the given stored repository key: the ones
    /// the caller showed the user and had
    /// confirmed. A channel created in, moved into or removed from the project
    /// since then refuses the whole close, so nothing is deleted that the user
    /// was not told about. Once it commits it is that close, and every other
    /// client is sent it as one.
    CloseConfirmedProject {
        repository: PathBuf,
        channels: std::collections::BTreeSet<ChannelId>,
    },
    /// Moves `source` to just before `before`, or to the end, in
    /// [`WorkspaceModel::project_order`], against the order the registry holds
    /// rather than the one the window last saw: see [`reorder_projects`].
    /// `fallback` is every project in the order the window showed them.
    ReorderProjects {
        source: PathBuf,
        before: Option<PathBuf>,
        fallback: Vec<PathBuf>,
    },
    /// Sets [`WorkspaceModel::project_order`] only while nothing is arranged:
    /// how a window carries over an order it arranged before the order was
    /// shared, without overwriting one another window has arranged since.
    SeedProjectOrder { order: Vec<PathBuf> },
    /// Retires an empty destination only while it has no user-given name.
    RetireUnnamedChannel {
        home: ChannelIncarnation,
        expected_view_revision: u64,
    },
    /// The name an agent gives a channel, or with an empty title removes
    /// that name. It ranks below the person's: it shows only while the
    /// person has not named the channel, and never changes their name. A
    /// no-op on an unknown id. Appended in
    /// [`AGENT_NAMES`](crate::terminal_ipc::AGENT_NAMES): a client
    /// from before it is not sent one (see `agent_name_for_peer`).
    AgentRetitleChannel {
        id: ChannelId,
        #[serde(serialize_with = "agent_name_for_peer")]
        title: String,
    },
}

/// An agent's name, which a client from before
/// [`AGENT_NAMES`](crate::terminal_ipc::AGENT_NAMES) has no edit to read:
/// there it refuses to encode, and the daemon withholds the message holding
/// it.
fn agent_name_for_peer<S: serde::Serializer>(
    title: &str,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    if crate::terminal_ipc::encoding_before(crate::terminal_ipc::AGENT_NAMES) {
        return Err(serde::ser::Error::custom(format!(
            "a client before protocol {} cannot read an agent's name",
            crate::terminal_ipc::AGENT_NAMES
        )));
    }
    serializer.serialize_str(title)
}

impl ModelEdit {
    /// Resolves this edit's repository key, once, at the boundary.
    ///
    /// Every producer spells a path in its own terms - a symlinked checkout, a
    /// trailing slash, a `..` - and the key has to be the same string in all of
    /// them or one project becomes two.
    pub fn canonicalized(self) -> Result<Self, String> {
        Ok(match self {
            Self::OpenProject {
                repository,
                name,
                kind,
            } => Self::OpenProject {
                repository: canonical_repository(&repository)?,
                name,
                kind,
            },
            Self::ReopenProject {
                repository,
                name,
                kind,
            } => Self::ReopenProject {
                repository: canonical_repository(&repository)?,
                name,
                kind,
            },
            Self::ResetNavigation { repository } => Self::ResetNavigation {
                repository: canonical_repository(&repository)?,
            },
            Self::ReorderNavigation {
                repository,
                source,
                before,
                fallback,
            } => Self::ReorderNavigation {
                repository: canonical_repository(&repository)?,
                source,
                before,
                fallback,
            },
            Self::CloseProject { repository } => Self::CloseProject {
                repository: canonical_repository(&repository)?,
            },
            Self::CloseConfirmedProject { ref repository, .. } => {
                // The confirmation is for this exact registry key. An old
                // missing path can now resolve to another registered project.
                require_absolute_repository(repository)?;
                self
            }
            Self::ReorderProjects {
                source,
                before,
                fallback,
            } => Self::ReorderProjects {
                source: canonical_repository(&source)?,
                before: before
                    .map(|before| canonical_repository(&before))
                    .transpose()?,
                fallback: canonical_repositories(fallback)?,
            },
            Self::SeedProjectOrder { order } => Self::SeedProjectOrder {
                order: canonical_repositories(order)?,
            },
            Self::CreateChannel {
                id,
                repository,
                title,
                title_source,
                checkout,
            } => {
                let repository = canonical_repository(&repository)?;
                let checkout = match checkout {
                    Some(checkout) => canonical_channel_checkout(&repository, &checkout)?,
                    None => None,
                };
                Self::CreateChannel {
                    id,
                    repository,
                    title,
                    title_source,
                    checkout,
                }
            }
            Self::SeedView {
                scope,
                panes,
                closed,
            } => Self::SeedView {
                scope: scope.canonicalized()?,
                panes,
                closed,
            },
            Self::ChangeView {
                scope,
                expected_revision,
                operation,
                mut change,
            } => {
                if let views::Change::Transfer { destination, .. } = &mut change {
                    *destination = destination.clone().canonicalized()?;
                }
                Self::ChangeView {
                    scope: scope.canonicalized()?,
                    expected_revision,
                    operation,
                    change,
                }
            }
            edit @ (Self::RetitleChannel { .. }
            | Self::SuggestChannelTitle { .. }
            | Self::SuggestConversationTitle { .. }
            | Self::DeleteChannel { .. }
            | Self::AgentsChanged
            | Self::RetiredChannelWorkChanged
            | Self::RetireEmptyChannel { .. }
            | Self::RetireUnnamedChannel { .. }
            | Self::AgentRetitleChannel { .. }) => edit,
        })
    }

    /// This edit as other clients are told about it once it has committed.
    ///
    /// A confirmed close's precondition belongs to the client that asked; the
    /// close that held is the one every window already knows how to fold.
    pub fn committed(&self) -> std::borrow::Cow<'_, Self> {
        match self {
            Self::CloseConfirmedProject { repository, .. } => {
                std::borrow::Cow::Owned(Self::CloseProject {
                    repository: repository.clone(),
                })
            }
            Self::RetireUnnamedChannel {
                home,
                expected_view_revision,
            } => std::borrow::Cow::Owned(Self::RetireEmptyChannel {
                home: *home,
                expected_view_revision: *expected_view_revision,
            }),
            edit => std::borrow::Cow::Borrowed(edit),
        }
    }
}

/// The most projects an order edit names. The registry refuses a longer one
/// before resolving any of its paths.
pub const MAX_ORDERED_PROJECTS: usize = 4096;

fn canonical_repositories(paths: Vec<PathBuf>) -> Result<Vec<PathBuf>, String> {
    if paths.len() > MAX_ORDERED_PROJECTS {
        return Err(format!(
            "a project order names at most {MAX_ORDERED_PROJECTS} projects"
        ));
    }
    paths
        .iter()
        .map(|path| canonical_repository(path))
        .collect()
}

/// Resolves `path` into the shared project key.
///
/// A relative path is rejected rather than resolved: the daemon's working
/// directory has nothing to do with the client's, so resolving one against the
/// other would invent a project somewhere nobody asked for.
pub fn canonical_repository(path: &Path) -> Result<PathBuf, String> {
    require_absolute_repository(path)?;
    // A checkout that has been removed from disk cannot be resolved at all, and
    // still has to be closable and listable, so its own absolute path stands in
    // for itself rather than failing the edit that retires it.
    if crate::device::is_remote() {
        return Ok(path.to_path_buf());
    }
    Ok(std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf()))
}

fn require_absolute_repository(path: &Path) -> Result<(), String> {
    if path.is_absolute() {
        Ok(())
    } else {
        Err(format!(
            "a repository key must be absolute, but `{}` is relative",
            path.display()
        ))
    }
}

/// Resolves a channel's checkout against its canonical repository key: `None`
/// for the repository's main checkout, the canonical path of one of its linked
/// worktrees, and an error for anything else.
///
/// Git records a linked worktree twice, each record naming the other: the
/// checkout's `.git` file names an administrative directory under the common
/// directory's `worktrees/`, which is the repository key, and that
/// directory's `gitdir` file names the checkout's `.git` back. These are the
/// files `git worktree list` itself reads. Reading them here keeps the check
/// to a few small reads at the boundary, before the registry takes its
/// writer, instead of a `git` process per edit, and it cannot accept a copied
/// `.git` file or a worktree of another repository.
pub fn canonical_checkout(repository: &Path, checkout: &Path) -> Result<Option<PathBuf>, String> {
    resolve_checkout(repository, checkout, false)
}

/// Resolves a channel's checkout, retaining an absent path for a channel
/// whose worktree was removed. An existing checkout must belong to the project.
pub fn canonical_channel_checkout(
    repository: &Path,
    checkout: &Path,
) -> Result<Option<PathBuf>, String> {
    resolve_checkout(repository, checkout, true)
}

fn resolve_checkout(
    repository: &Path,
    checkout: &Path,
    retain_missing: bool,
) -> Result<Option<PathBuf>, String> {
    if !checkout.is_absolute() {
        return Err(format!(
            "a channel's checkout must be absolute, but `{}` is relative",
            checkout.display()
        ));
    }
    // As with the repository key, a remote device's daemon checks its own
    // files when the edit reaches it.
    if crate::device::is_remote() {
        return Ok((checkout != repository
            && !(retain_missing && main_checkout_location(repository, checkout)))
        .then(|| checkout.to_path_buf()));
    }
    let checkout = match std::fs::canonicalize(checkout) {
        Ok(path) => path,
        Err(error)
            if retain_missing
                && matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
        {
            return Ok(
                (!main_checkout_location(repository, checkout)).then(|| checkout.to_path_buf())
            );
        }
        Err(error) => {
            return Err(format!(
                "the checkout `{}` cannot be used for a channel: {error}",
                checkout.display()
            ));
        }
    };
    let dot_git = checkout.join(".git");
    // A folder project is its own checkout, and a Git project's main checkout
    // holds the common directory itself or, as a submodule or a checkout made
    // with `--separate-git-dir` does, a `.git` file naming it.
    let names_repository = |git: Option<PathBuf>| {
        git.and_then(|git| std::fs::canonicalize(git).ok())
            .is_some_and(|git| git == repository)
    };
    if checkout == repository
        || names_repository(Some(dot_git.clone()))
        || names_repository(gitdir_line(&dot_git))
    {
        return Ok(None);
    }
    let linked = || -> Option<()> {
        let administrative = std::fs::canonicalize(gitdir_line(&dot_git)?).ok()?;
        let worktrees = std::fs::canonicalize(repository.join("worktrees")).ok()?;
        let named_back =
            std::fs::canonicalize(gitdir_line(&administrative.join("gitdir"))?).ok()?;
        (administrative.parent() == Some(worktrees.as_path())
            && std::fs::canonicalize(&dot_git).is_ok_and(|git| git == named_back))
        .then_some(())
    };
    match linked() {
        Some(()) => Ok(Some(checkout)),
        None => Err(format!(
            "`{}` is not a worktree of the repository `{}`",
            checkout.display(),
            repository.display()
        )),
    }
}

/// The main checkout of an ordinary Git project or folder, even when absent.
pub fn main_checkout_location(repository: &Path, checkout: &Path) -> bool {
    checkout == repository
        || (repository.file_name().is_some_and(|name| name == ".git")
            && repository.parent() == Some(checkout))
}

/// The branch checked out at `checkout`, a checkout of `repository` (its common
/// Git directory), read from Git's own files. A worktree removed from disk
/// keeps its administrative directory until `git worktree prune`, so its branch
/// is still found there. `None` for a detached HEAD, a folder or an unreadable
/// checkout.
pub fn checkout_branch(repository: &Path, checkout: &Path) -> Option<String> {
    let dot_git = checkout.join(".git");
    let administrative = if dot_git.is_dir() {
        crate::git_marker::present(&dot_git)
            .unwrap_or(true)
            .then(|| dot_git.clone())
    } else {
        gitdir_line(&dot_git)
    }
    .or_else(|| registered_linked_worktree(repository, checkout))?;
    let head = std::fs::read_to_string(administrative.join("HEAD")).ok()?;
    head.trim_end()
        .strip_prefix("ref: refs/heads/")
        .filter(|branch| !branch.is_empty())
        .map(str::to_owned)
}

/// A linked checkout can be absent while Git still holds its administrative
/// directory. The back pointer identifies its exact location until Git prunes it.
pub fn registered_linked_worktree(repository: &Path, checkout: &Path) -> Option<PathBuf> {
    let marker = checkout.join(".git");
    std::fs::read_dir(repository.join("worktrees"))
        .ok()?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .find(|administrative| {
            gitdir_line(&administrative.join("gitdir")).is_some_and(|named| {
                named == marker
                    || crate::project_location::canonicalize_with_missing_tail(&named)
                        .is_ok_and(|path| path == marker)
            })
        })
}

/// The linked worktrees of `repository` (a project's common Git directory)
/// that are on disk, read from Git's administrative directories as
/// `git worktree list` reads them. Each is checked both ways, as a channel's
/// checkout is ([`canonical_checkout`]), and given canonical. A folder, or a
/// repository without linked worktrees, has none.
pub fn linked_worktrees(repository: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(repository.join("worktrees")) else {
        return Vec::new();
    };
    let mut checkouts = entries
        .filter_map(Result::ok)
        .filter_map(|entry| gitdir_line(&entry.path().join("gitdir")))
        .filter_map(|marker| marker.parent().map(Path::to_path_buf))
        .filter_map(|checkout| canonical_checkout(repository, &checkout).ok().flatten())
        .collect::<Vec<_>>();
    checkouts.sort();
    checkouts.dedup();
    checkouts
}

/// The path a small Git pointer file names: a checkout's `.git` file
/// (`gitdir: PATH`) or a worktree's administrative `gitdir` file (`PATH`).
/// A relative path is relative to the checkout or administrative directory
/// holding it, which joining it to that directory resolves.
pub(crate) fn gitdir_line(file: &Path) -> Option<PathBuf> {
    use std::io::Read;
    let mut text = String::new();
    // Both files hold one line; a larger one is not a pointer file.
    std::fs::File::open(file)
        .ok()?
        .take(64 * 1024)
        .read_to_string(&mut text)
        .ok()?;
    let line = text.lines().next()?.trim_end();
    let path = line.strip_prefix("gitdir: ").unwrap_or(line);
    (!path.is_empty()).then(|| file.parent().unwrap_or(file).join(path))
}

/// Name a project from a verified checkout when available. The common Git
/// directory is a stable identity, but may be stored outside the checkout.
pub fn repository_display_name(repository: &Path, checkout: Option<&Path>) -> String {
    let location = checkout.unwrap_or_else(|| primary_checkout(repository));
    location
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| location.display().to_string())
}

/// The conventional location implied by a project key: the parent of an
/// in-checkout `.git` directory, or the key itself. This is a lexical fallback
/// that also works for missing checkouts and paths on another device.
pub fn primary_checkout(repository: &Path) -> &Path {
    match repository.parent() {
        Some(parent) if repository.file_name().is_some_and(|name| name == ".git") => parent,
        _ => repository,
    }
}

/// A Git repository with one linked worktree, for tests of checkouts.
#[cfg(any(test, feature = "test-support"))]
pub struct CheckoutFixture {
    pub directory: tempfile::TempDir,
    /// The repository key: the common Git directory, canonical.
    pub repository: PathBuf,
    pub main: PathBuf,
    pub linked: PathBuf,
}

#[cfg(any(test, feature = "test-support"))]
impl CheckoutFixture {
    #[allow(
        clippy::new_without_default,
        reason = "it creates repositories on disk, which is no default value"
    )]
    pub fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let main = directory.path().join("repo");
        std::fs::create_dir(&main).unwrap();
        let git = |arguments: &[&str]| {
            let status = std::process::Command::new("git")
                .args(arguments)
                .current_dir(&main)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_SYSTEM", "/dev/null")
                .env("GIT_AUTHOR_NAME", "Cagents")
                .env("GIT_AUTHOR_EMAIL", "cagents@example.invalid")
                .env("GIT_COMMITTER_NAME", "Cagents")
                .env("GIT_COMMITTER_EMAIL", "cagents@example.invalid")
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .expect("git runs");
            assert!(status.success(), "git {arguments:?}");
        };
        git(&["init", "--quiet"]);
        git(&["commit", "--quiet", "--allow-empty", "-m", "start"]);
        git(&["worktree", "add", "--quiet", "-b", "feature", "../feature"]);
        let main = std::fs::canonicalize(&main).unwrap();
        Self {
            repository: main.join(".git"),
            linked: std::fs::canonicalize(directory.path().join("feature")).unwrap(),
            main,
            directory,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ChannelTitleSource;

    /// Daemons of other versions refuse in the same words, so the literal is
    /// the contract rather than the constant.
    #[test]
    fn a_start_refused_for_its_closed_project_is_told_from_any_other() {
        for refused in [
            "The target project is not open",
            "The saved native conversation could not be reattached. The target project is not open",
        ] {
            assert!(refused_for_closed_project(refused), "{refused}");
        }
        for other in [
            "",
            "The approved agent directory changed: /repo no longer names it",
            "The provider said: The target project is not open",
            "The target project is not open yet",
        ] {
            assert!(!refused_for_closed_project(other), "{other}");
        }
    }

    #[test]
    fn linked_worktrees_are_only_those_whose_checkout_names_the_repository_back() {
        let fixture = CheckoutFixture::new();
        assert_eq!(
            linked_worktrees(&fixture.repository),
            [fixture.linked.clone()]
        );
        // An administrative entry naming a directory that doesn't name it
        // back, or names another repository, isn't one of its worktrees.
        let other = CheckoutFixture::new();
        for (name, outside) in [
            ("stranger", fixture.directory.path().join("stranger")),
            ("borrowed", other.linked.clone()),
        ] {
            let administrative = fixture.repository.join("worktrees").join(name);
            std::fs::create_dir_all(&administrative).unwrap();
            std::fs::create_dir_all(&outside).unwrap();
            std::fs::write(
                administrative.join("gitdir"),
                format!("{}\n", outside.join(".git").display()),
            )
            .unwrap();
        }
        assert_eq!(
            linked_worktrees(&fixture.repository),
            [fixture.linked.clone()]
        );
        assert!(linked_worktrees(&fixture.main).is_empty());
        std::fs::remove_dir_all(&fixture.linked).unwrap();
        assert!(linked_worktrees(&fixture.repository).is_empty());
    }

    #[test]
    fn creating_a_channel_keeps_a_removed_checkout_without_admitting_it_for_execution() {
        let fixture = CheckoutFixture::new();
        let edit = ModelEdit::CreateChannel {
            id: ChannelId::new(),
            repository: fixture.repository.clone(),
            title: "feature".into(),
            title_source: ChannelTitleSource::Manual,
            checkout: Some(fixture.linked.clone()),
        };
        std::fs::remove_dir_all(&fixture.linked).unwrap();
        assert!(canonical_checkout(&fixture.repository, &fixture.linked).is_err());
        assert_eq!(edit.clone().canonicalized().unwrap(), edit);

        std::fs::create_dir(&fixture.linked).unwrap();
        assert!(
            edit.canonicalized().is_err(),
            "an unrelated directory is never a checkout"
        );
    }

    /// A channel's checkout is its repository's main checkout (`None`) or one
    /// of its linked worktrees, whatever spelling names it; anything else is
    /// refused before it reaches the registry.
    #[test]
    fn a_channel_checkout_is_the_main_checkout_or_a_worktree_of_its_repository() {
        let fixture = CheckoutFixture::new();
        let repository = &fixture.repository;
        assert_eq!(canonical_checkout(repository, &fixture.main), Ok(None));
        assert_eq!(
            canonical_checkout(repository, &fixture.linked),
            Ok(Some(fixture.linked.clone()))
        );
        // Another spelling of the same worktree resolves to the same key.
        let spelled = fixture.main.join("..").join("feature").join(".");
        assert_eq!(
            canonical_checkout(repository, &spelled),
            Ok(Some(fixture.linked.clone()))
        );
        assert!(canonical_checkout(repository, Path::new("feature")).is_err());
        // A directory that is not a checkout, a missing one, and one inside
        // the worktree that is not its root.
        let plain = fixture.directory.path().join("plain");
        std::fs::create_dir(&plain).unwrap();
        assert!(canonical_checkout(repository, &plain).is_err());
        assert!(canonical_checkout(repository, &fixture.directory.path().join("gone")).is_err());
        let nested = fixture.linked.join("nested");
        std::fs::create_dir(&nested).unwrap();
        assert!(canonical_checkout(repository, &nested).is_err());
        // A copied `.git` file names the worktree's administrative directory,
        // which names the real worktree back, not the copy.
        let copy = fixture.directory.path().join("copy");
        std::fs::create_dir(&copy).unwrap();
        std::fs::copy(fixture.linked.join(".git"), copy.join(".git")).unwrap();
        assert!(canonical_checkout(repository, &copy).is_err());
        // A main checkout whose `.git` file names the repository, as a
        // submodule's or one made with `--separate-git-dir` does.
        let separate = fixture.directory.path().join("separate");
        std::fs::create_dir(&separate).unwrap();
        std::fs::write(
            separate.join(".git"),
            format!("gitdir: {}\n", repository.display()),
        )
        .unwrap();
        assert_eq!(canonical_checkout(repository, &separate), Ok(None));
        // A worktree of another repository is not one of this repository's.
        let other = CheckoutFixture::new();
        assert!(canonical_checkout(repository, &other.linked).is_err());
        // A folder project is its own and only checkout.
        let folder = std::fs::canonicalize(&plain).unwrap();
        assert_eq!(canonical_checkout(&folder, &folder), Ok(None));
        assert!(canonical_checkout(&folder, &fixture.linked).is_err());
    }

    #[test]
    fn an_empty_git_directory_does_not_hide_a_registered_worktree_branch() {
        let fixture = CheckoutFixture::new();
        let marker = fixture.linked.join(".git");
        std::fs::remove_file(&marker).unwrap();
        std::fs::create_dir(&marker).unwrap();
        assert_eq!(
            checkout_branch(&fixture.repository, &fixture.linked).as_deref(),
            Some("feature")
        );
    }

    /// Postcard is positional: a carried older CLI's channel creation has no
    /// checkout, and is read in its own protocol's scope as one in the main
    /// checkout, while a current one round trips. An older CLI is sent
    /// channels without the field.
    #[test]
    fn older_clients_create_and_read_channels_without_a_checkout() {
        use crate::terminal_ipc::{CHANNEL_CHECKOUT, decoding_from, encoding_for};
        #[derive(Serialize)]
        enum OlderEdit {
            _OpenProject,
            _ReopenProject,
            _CloseProject,
            CreateChannel {
                id: ChannelId,
                repository: PathBuf,
                title: String,
                title_source: ChannelTitleSource,
            },
        }
        let id = ChannelId::new();
        let older = postcard::to_allocvec(&OlderEdit::CreateChannel {
            id,
            repository: "/repo/.git".into(),
            title: "Older".into(),
            title_source: ChannelTitleSource::Manual,
        })
        .unwrap();
        let created = ModelEdit::CreateChannel {
            id,
            repository: "/repo/.git".into(),
            title: "Older".into(),
            title_source: ChannelTitleSource::Manual,
            checkout: None,
        };
        assert_eq!(
            decoding_from(CHANNEL_CHECKOUT - 1, || postcard::from_bytes::<ModelEdit>(
                &older
            ))
            .unwrap(),
            created
        );
        let current = ModelEdit::CreateChannel {
            id,
            repository: "/repo/.git".into(),
            title: "Feature".into(),
            title_source: ChannelTitleSource::Manual,
            checkout: Some("/repo/worktrees/feature".into()),
        };
        let bytes = postcard::to_allocvec(&current).unwrap();
        assert_eq!(postcard::from_bytes::<ModelEdit>(&bytes).unwrap(), current);

        let channel = ModelChannel {
            id,
            repository: "/repo/.git".into(),
            title: "Feature".into(),
            title_source: ChannelTitleSource::Manual,
            ordinal: 3,
            checkout: Some("/repo/worktrees/feature".into()),
            internal: true,
            agent_title: None,
        };
        #[derive(Deserialize)]
        struct OlderChannel {
            id: ChannelId,
            repository: PathBuf,
            title: String,
            _title_source: ChannelTitleSource,
            ordinal: u32,
        }
        let sent = encoding_for(CHANNEL_CHECKOUT - 1, || postcard::to_allocvec(&channel)).unwrap();
        let (read, rest) = postcard::take_from_bytes::<OlderChannel>(&sent).unwrap();
        assert!(
            rest.is_empty(),
            "nothing follows the fields an older client knows"
        );
        assert_eq!(
            (read.id, read.repository, read.title, read.ordinal),
            (id, channel.repository.clone(), channel.title.clone(), 3)
        );
        // A client from before channels were marked internal reads the
        // checkout and nothing after it.
        #[derive(Deserialize)]
        struct UnmarkedChannel {
            _id: ChannelId,
            _repository: PathBuf,
            _title: String,
            _title_source: ChannelTitleSource,
            _ordinal: u32,
            checkout: Option<PathBuf>,
        }
        let sent = encoding_for(crate::terminal_ipc::INTERNAL_CHANNELS - 1, || {
            postcard::to_allocvec(&channel)
        })
        .unwrap();
        let (read, rest) = postcard::take_from_bytes::<UnmarkedChannel>(&sent).unwrap();
        assert!(rest.is_empty(), "the mark isn't sent to it");
        assert_eq!(read.checkout, channel.checkout);
        let bytes = postcard::to_allocvec(&channel).unwrap();
        assert_eq!(
            postcard::from_bytes::<ModelChannel>(&bytes).unwrap(),
            channel
        );
    }

    fn paths(names: &[&str]) -> Vec<PathBuf> {
        names
            .iter()
            .map(|name| PathBuf::from(format!("/{name}")))
            .collect()
    }

    #[test]
    fn project_moves_start_from_the_shown_order_and_never_arrange_by_accident() {
        let shown = paths(&["a", "b", "c"]);
        let mut order = Vec::new();
        assert!(
            !reorder_projects(&mut order, Path::new("/c"), None, &shown),
            "moving the last project to the end moves nothing"
        );
        assert!(order.is_empty(), "so nothing becomes arranged");
        assert!(reorder_projects(
            &mut order,
            Path::new("/c"),
            Some(Path::new("/a")),
            &shown
        ));
        assert_eq!(order, paths(&["c", "a", "b"]));
        // A window that missed that move, and a project opened since, which
        // joins after the arranged ones.
        let stale = paths(&["a", "b", "c", "d"]);
        assert!(reorder_projects(
            &mut order,
            Path::new("/b"),
            Some(Path::new("/c")),
            &stale
        ));
        assert_eq!(order, paths(&["b", "c", "a", "d"]));
        let held = order.clone();
        assert!(!reorder_projects(&mut order, Path::new("/x"), None, &stale));
        assert!(!reorder_projects(
            &mut order,
            Path::new("/a"),
            Some(Path::new("/x")),
            &stale
        ));
        assert_eq!(order, held, "an unknown project moves nothing");
    }

    #[test]
    fn projects_list_in_the_shared_order_then_by_path() {
        let mut model = WorkspaceModel::default();
        for (ordinal, name) in ["repositories", "AIEvalSuite", "bitlearn", "redact"]
            .into_iter()
            .enumerate()
        {
            // The folder holding the others is a project too, as on #4450's
            // device.
            let repository = match name {
                "repositories" => PathBuf::from("/home/u/repositories"),
                name => PathBuf::from(format!("/home/u/repositories/{name}")),
            };
            model.projects.push(ModelProject {
                repository,
                name: name.into(),
                kind: ProjectKind::Git,
                ordinal: ordinal as u32,
            });
        }
        let names = |model: &WorkspaceModel| {
            model
                .projects_in_order()
                .into_iter()
                .map(|project| project.name.clone())
                .collect::<Vec<_>>()
        };
        // Unarranged, by path: the folder first, then uppercase before lowercase.
        assert_eq!(
            names(&model),
            ["repositories", "AIEvalSuite", "bitlearn", "redact"]
        );
        model.fold(
            1,
            &ModelEdit::SeedProjectOrder {
                order: vec![
                    "/home/u/repositories/redact".into(),
                    "/home/u/repositories".into(),
                ],
            },
        );
        assert_eq!(
            names(&model),
            ["redact", "repositories", "AIEvalSuite", "bitlearn"]
        );
        // A seed never replaces an arrangement.
        model.fold(
            2,
            &ModelEdit::SeedProjectOrder {
                order: vec!["/home/u/repositories/bitlearn".into()],
            },
        );
        assert_eq!(names(&model)[0], "redact");
        model.fold(
            3,
            &ModelEdit::CloseProject {
                repository: "/home/u/repositories/redact".into(),
            },
        );
        assert_eq!(model.project_order, [PathBuf::from("/home/u/repositories")]);
    }

    #[test]
    fn an_older_client_is_sent_the_model_without_the_project_order() {
        use crate::terminal_ipc::{PROJECT_ORDER, decoding_from, encoding_for};
        let mut model = WorkspaceModel {
            identity: Uuid::new_v4(),
            sequence: 4,
            ..WorkspaceModel::default()
        };
        let unarranged = postcard::to_allocvec(&model).unwrap();
        model.project_order = paths(&["a"]);
        let sent = encoding_for(PROJECT_ORDER - 1, || postcard::to_allocvec(&model)).unwrap();
        // The empty project order and agent browser panes take a byte each.
        assert_eq!(
            sent.as_slice(),
            &unarranged[..unarranged.len() - 2],
            "the older layout ends where the project order would begin"
        );
        let sentinel = 42u8;
        let framed = encoding_for(PROJECT_ORDER - 1, || {
            postcard::to_allocvec(&(&model, sentinel))
        })
        .unwrap();
        let (older, trailing): (WorkspaceModel, u8) =
            decoding_from(PROJECT_ORDER - 1, || postcard::from_bytes(&framed)).unwrap();
        assert_eq!(
            older,
            WorkspaceModel {
                project_order: Vec::new(),
                browser_agents: Vec::new(),
                ..model.clone()
            }
        );
        assert_eq!(trailing, sentinel);
        let bytes = postcard::to_allocvec(&model).unwrap();
        assert_eq!(
            postcard::from_bytes::<WorkspaceModel>(&bytes).unwrap(),
            model
        );
        for edit in [
            ModelEdit::ReorderProjects {
                source: "/a".into(),
                before: None,
                fallback: paths(&["a"]),
            },
            ModelEdit::SeedProjectOrder {
                order: paths(&["a"]),
            },
        ] {
            let bytes = postcard::to_allocvec(&edit).unwrap();
            assert!(bytes[0] >= 16, "appended after every earlier edit");
            assert_eq!(postcard::from_bytes::<ModelEdit>(&bytes).unwrap(), edit);
        }
    }

    #[test]
    fn an_older_client_is_sent_the_model_and_edges_without_agent_browser_panes() {
        use crate::{
            browser_agent::{BrowserAgent, BrowserControl},
            terminal_ipc::{BROWSER_AGENTS, decoding_from, encoding_for},
        };
        let mut model = WorkspaceModel {
            identity: Uuid::new_v4(),
            sequence: 4,
            project_order: paths(&["a"]),
            ..WorkspaceModel::default()
        };
        let without = postcard::to_allocvec(&model).unwrap();
        model.browser_agents = vec![BrowserAgent {
            browser: crate::model::BrowserId::new(),
            lineage: crate::agent_execution::Lineage(crate::model::TerminalId::new()),
            name: "scout".into(),
            control: BrowserControl::Person,
        }];
        let sent = encoding_for(BROWSER_AGENTS - 1, || postcard::to_allocvec(&model)).unwrap();
        assert_eq!(
            sent.as_slice(),
            &without[..without.len() - 1],
            "the older layout ends where the agent browser panes would begin"
        );
        let sentinel = 42u8;
        let framed = encoding_for(BROWSER_AGENTS - 1, || {
            postcard::to_allocvec(&(&model, sentinel))
        })
        .unwrap();
        let (older, trailing): (WorkspaceModel, u8) =
            decoding_from(BROWSER_AGENTS - 1, || postcard::from_bytes(&framed)).unwrap();
        assert_eq!(
            older,
            WorkspaceModel {
                browser_agents: Vec::new(),
                ..model.clone()
            }
        );
        assert_eq!(trailing, sentinel);
        let bytes = postcard::to_allocvec(&model).unwrap();
        assert_eq!(
            postcard::from_bytes::<WorkspaceModel>(&bytes).unwrap(),
            model
        );

        let effects = delta::EditEffects {
            browser_agents: Some(model.browser_agents.clone()),
            ..delta::EditEffects::default()
        };
        assert!(!effects.is_empty());
        let plain = postcard::to_allocvec(&delta::EditEffects::default()).unwrap();
        let sent = encoding_for(BROWSER_AGENTS - 1, || postcard::to_allocvec(&effects)).unwrap();
        assert_eq!(
            sent.as_slice(),
            &plain[..plain.len() - 1],
            "an older client's edge omits the agent browser panes"
        );
        let bytes = postcard::to_allocvec(&effects).unwrap();
        assert_eq!(
            postcard::from_bytes::<delta::EditEffects>(&bytes).unwrap(),
            effects
        );
    }

    #[test]
    fn navigation_folding_keeps_missing_channels_above_the_saved_mixed_order() {
        let repository = PathBuf::from("/repo/.git");
        let worktree = NavigationItem::Worktree("/repo".into());
        let old = NavigationItem::Channel(ChannelId::new());
        let first = NavigationItem::Channel(ChannelId::new());
        let newest = NavigationItem::Channel(ChannelId::new());
        let added_worktree = NavigationItem::Worktree("/repo/.worktrees/new".into());
        let mut model = WorkspaceModel::default();
        model.navigation_orders.push(NavigationOrder {
            repository: repository.clone(),
            items: vec![worktree.clone(), old.clone()],
        });
        let visible = vec![
            newest.clone(),
            first.clone(),
            worktree.clone(),
            old.clone(),
            added_worktree,
        ];
        model.fold(
            1,
            &ModelEdit::ReorderNavigation {
                repository,
                source: worktree,
                before: Some(old),
                fallback: visible.clone(),
            },
        );
        assert_eq!(model.navigation_orders[0].items, visible);
    }

    #[test]
    fn conversation_title_proof_roundtrips_without_changing_existing_edit_prefix() {
        let old = ModelEdit::SuggestChannelTitle {
            id: ChannelId::new(),
            title: "old".into(),
            source: ChannelTitleSource::Provider,
        };
        assert_eq!(postcard::to_allocvec(&old).unwrap()[0], 7);
        let edit = ModelEdit::SuggestConversationTitle {
            id: ChannelId::new(),
            card: crate::model::CardId::new(),
            expected_revision: 23,
            title: "Bundle encryption".into(),
            source: ChannelTitleSource::Provider,
        };
        let bytes = postcard::to_allocvec(&edit).unwrap();
        assert_eq!(bytes[0], 12);
        assert_eq!(postcard::from_bytes::<ModelEdit>(&bytes).unwrap(), edit);
    }

    #[test]
    fn channel_edits_keep_their_positions_after_channel_work_was_retired() {
        let home = ChannelIncarnation {
            registry: Uuid::new_v4(),
            channel: ChannelId::new(),
            creation_ordinal: 73,
        };
        for (edit, tag) in [
            (ModelEdit::RetiredChannelWorkChanged, 13),
            (
                ModelEdit::RetireEmptyChannel {
                    home,
                    expected_view_revision: u64::MAX,
                },
                14,
            ),
            (
                ModelEdit::RetireUnnamedChannel {
                    home,
                    expected_view_revision: u64::MAX,
                },
                18,
            ),
        ] {
            let canonical = edit.clone().canonicalized().unwrap();
            assert_eq!(canonical, edit);
            assert_eq!(canonical.clone().canonicalized().unwrap(), edit);
            let bytes = postcard::to_allocvec(&canonical).unwrap();
            assert_eq!(bytes[0], tag);
            assert_eq!(postcard::from_bytes::<ModelEdit>(&bytes).unwrap(), edit);
        }
        // An older CLI encoded the retired edit with its captured channel. Its
        // tag still decodes, as the retired edit the daemon refuses.
        let mut older = vec![13];
        older.extend(postcard::to_allocvec(&home).unwrap());
        assert_eq!(
            postcard::from_bytes::<ModelEdit>(&older).unwrap(),
            ModelEdit::RetiredChannelWorkChanged
        );
    }

    #[test]
    fn agent_display_membership_survives_stale_records_without_changing_execution() {
        use crate::{
            agent::Provider,
            agent_execution::{Agent, HostedSession, Origin, Spec, Surface, Target},
            model::{AgentId, CardId, CardKind, LaunchRecipe, TerminalId},
            workspace_model::views::{Pane, Scope, View},
        };
        let original = Scope::Channel(ChannelId::new());
        let moved = Scope::Channel(ChannelId::new());
        let session = crate::chat::Session {
            id: TerminalId::new(),
            launch: crate::chat::Launch {
                provider: Provider::Codex,
                session_id: None,
                recipe: LaunchRecipe {
                    program: "codex".into(),
                    arguments: vec![],
                    working_directory: "/execution-repo".into(),
                    environment: Default::default(),
                    unset_environment: Default::default(),
                },
                draft_model: None,
            },
            proof: Some(crate::model::HostSessionProof {
                host_session_id: crate::model::HostSessionId::new("host"),
                boot_id: crate::model::BootId::new("boot"),
                host_incarnation: crate::model::HostIncarnation::new("incarnation"),
            }),
            terminal: None,
            owned_codex_listener: None,
            native_continuity: Default::default(),
        };
        let agent = Agent {
            id: AgentId::new(),
            name: Some("live lead".into()),
            origin: Origin::User,
            spec: Spec {
                provider: Provider::Codex,
                account: None,
                target: Target {
                    repository: "/execution-repo".into(),
                    directory: "/execution-repo".into(),
                    placement: Some(original.clone()),
                },
                surface: Surface::Chat,
                model: None,
                permission_mode: None,
                reasoning_effort: None,
            },
            placement: original.clone(),
            session: Some(HostedSession::Chat(session.clone())),
            console: None,
            created_ms: 1,
            closed: false,
        };
        let id = CardId::from_uuid(agent.id.as_uuid());
        let pane = Pane {
            id,
            title: "Mailbox lead".into(),
            user_title: None,
            agent_title: None,
            pending_terminal_start: false,
            width_fraction: 0.5,
            kind: CardKind::Chat(session),
            scope: Some("/execution-repo".into()),
        };
        let mut model = WorkspaceModel::default();
        assert_eq!(model.agent_view_scope(&agent), Some(&original));
        let mut source = View::empty(original.clone());
        source.retired.push(id);
        model.views.push(source);
        assert_eq!(
            model.agent_view_scope(&agent),
            None,
            "closed panes stay closed"
        );
        let mut destination = View::empty(moved.clone());
        destination.panes.push(pane.clone());
        model.views.push(destination);
        assert_eq!(model.agent_view_scope(&agent), Some(&moved));
        let restored: WorkspaceModel =
            serde_json::from_str(&serde_json::to_string(&model).unwrap()).unwrap();
        assert_eq!(
            restored.agent_view_scope(&agent),
            Some(&moved),
            "reconnect follows durable pane membership"
        );
        let CardKind::Chat(promoted) = &mut model.views[1].panes[0].kind else {
            unreachable!()
        };
        promoted.launch.session_id = Some("confirmed-provider-thread".into());
        assert_eq!(
            model.agent_view_scope(&agent),
            Some(&moved),
            "thread promotion does not replace the actor"
        );
        assert_eq!(agent.placement, original);
        assert_eq!(
            agent.spec.target.repository,
            std::path::Path::new("/execution-repo")
        );
        // A legacy inventory alias can own the exact same actor.
        model.views[1].panes[0].id = CardId::new();
        assert_eq!(
            model.agent_view_scope(&agent),
            None,
            "an inventory alias must not create a second canonical pane"
        );
        model.views[1].panes[0].id = id;
        let mut conflicting = View::empty(Scope::Worktree {
            repository: "/execution-repo".into(),
            path: "/execution-repo/tree".into(),
        });
        conflicting.panes.push(pane);
        model.views.push(conflicting);
        assert_eq!(
            model.agent_view_scope(&agent),
            None,
            "ambiguous legacy membership chooses no view"
        );
        model.views.pop();
        let CardKind::Chat(session) = &mut model.views[1].panes[0].kind else {
            unreachable!()
        };
        session.proof.as_mut().unwrap().host_incarnation =
            crate::model::HostIncarnation::new("replacement");
        assert_eq!(
            model.agent_view_scope(&agent),
            None,
            "same session id cannot substitute a different host"
        );
        let HostedSession::Chat(source) = agent.session.as_ref().unwrap() else {
            unreachable!()
        };
        let proof = source.proof.clone().unwrap();
        let terminal = crate::model::TerminalSession {
            id: TerminalId::new(),
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            launch: source.launch.recipe.clone(),
            transcript_path: None,
            resume_hint: None,
            continuity: crate::model::TerminalContinuity::Live {
                host_session_id: proof.host_session_id,
                boot_id: proof.boot_id,
                host_incarnation: proof.host_incarnation,
            },
        };
        let mut terminal_agent = agent.clone();
        terminal_agent.spec.surface = Surface::Terminal;
        terminal_agent.console = Some(terminal.clone());
        model.views[1].panes[0].kind = CardKind::Terminal(terminal);
        let worktree = Scope::Worktree {
            repository: "/execution-repo".into(),
            path: "/execution-repo/tree".into(),
        };
        model.views[1].scope = worktree.clone();
        assert_eq!(
            model.agent_view_scope(&terminal_agent),
            Some(&worktree),
            "terminal presentation follows its console pane, not its native chat source"
        );
    }

    #[test]
    fn prompt_names_skip_attached_context_and_preserve_word_boundaries() {
        assert_eq!(
            channel_title_from_prompt(
                "# AGENTS.md instructions\n<INSTRUCTIONS>\nDo everything idiomatically\n</INSTRUCTIONS>\n\n## Repair channel navigation\nMore details"
            ),
            Some("Repair channel navigation".into())
        );
        assert_eq!(
            channel_title_from_prompt("```rust\nlet context = 1;\n```\n- Fix history paging"),
            Some("Fix history paging".into())
        );
        assert_eq!(
            channel_title_from_prompt("**Steps:**\n1. **Fix history paging**"),
            Some("Fix history paging".into())
        );
        assert_eq!(
            channel_title_from_prompt("\u{202e}\nMeaningful task"),
            Some("Meaningful task".into())
        );
        let title = channel_title_from_prompt(&"navigation ".repeat(20)).unwrap();
        assert!(title.chars().count() <= 80);
        assert!(title.ends_with("navigation…"));
        assert!(channel_title(&"界".repeat(100)).unwrap().chars().count() <= 80);
    }

    #[test]
    fn optimistic_title_suggestions_cannot_overwrite_manual_names() {
        let id = ChannelId::new();
        let mut model = WorkspaceModel::default();
        model.fold(
            1,
            &ModelEdit::CreateChannel {
                id,
                repository: "/repo".into(),
                title: String::new(),
                title_source: Default::default(),
                checkout: None,
            },
        );
        model.fold(
            2,
            &ModelEdit::SuggestChannelTitle {
                id,
                title: "Prompt fallback".into(),
                source: ChannelTitleSource::Prompt,
            },
        );
        model.fold(
            3,
            &ModelEdit::SuggestChannelTitle {
                id,
                title: "Provider name".into(),
                source: ChannelTitleSource::Provider,
            },
        );
        model.fold(
            4,
            &ModelEdit::RetitleChannel {
                id,
                title: "Provider name".into(),
            },
        );
        model.fold(
            5,
            &ModelEdit::SuggestChannelTitle {
                id,
                title: "Stale inferred name".into(),
                source: ChannelTitleSource::Provider,
            },
        );
        assert_eq!(model.channels[0].title, "Provider name");
        assert_eq!(model.channels[0].title_source, ChannelTitleSource::Manual);
    }
}
