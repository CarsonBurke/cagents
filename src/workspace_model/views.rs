//! Daemon-owned pane membership. Runtime residency, focus, scroll and drafts are
//! client state and never cross this boundary.
use crate::model::{CardId, CardKind, CardState, ChannelId};
use serde::{Deserialize, Serialize};
use std::hash::{Hash, Hasher};
use std::path::PathBuf;

/// A live view on one daemon. Project identity owns its worktree lifecycle;
/// the path distinguishes linked worktrees and ordinary folder strips.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Scope {
    Channel(ChannelId),
    Worktree { repository: PathBuf, path: PathBuf },
}

/// A window looks thousands of scopes up for one change of an agent, and
/// hashing both paths was much of that work. The end of `path` nearly always
/// tells worktrees apart: some tools name every checkout after its repository,
/// in a folder of its own.
impl Hash for Scope {
    fn hash<H: Hasher>(&self, state: &mut H) {
        match self {
            Self::Channel(channel) => channel.hash(state),
            Self::Worktree { path, .. } => {
                for part in path.components().rev().take(2) {
                    part.as_os_str().hash(state);
                }
            }
        }
    }
}

impl Scope {
    pub fn canonicalized(self) -> Result<Self, String> {
        match self {
            Self::Channel(_) => Ok(self),
            Self::Worktree { repository, path } => Ok(Self::Worktree {
                repository: super::canonical_repository(&repository)?,
                path: super::canonical_repository(&path)?,
            }),
        }
    }
}
impl From<ChannelId> for Scope {
    fn from(channel: ChannelId) -> Self {
        Self::Channel(channel)
    }
}

/// How long daemons through registry schema 53 retain applied view operation
/// UUIDs. The window publisher stops resending after a day for those daemons.
pub const OPERATION_RETENTION: std::time::Duration =
    std::time::Duration::from_secs(7 * 24 * 60 * 60);

/// Another window can have reopened the chat this one still shows as stopped,
/// so this neither names a Stop the reader may not have nor suggests closing
/// the pane, which would end that window's chat too.
pub const PANE_EDIT_BUSY: &str = "This pane's chat is already starting or running, perhaps from another window. Nothing was changed. Try again if it doesn't open here.";

pub const REMOVAL_SOURCE_CONFLICT: &str = "workspace view removal source conflict";

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Pane {
    pub id: CardId,
    pub title: String,
    /// The person's name for the pane, which shows over every other.
    #[serde(default)]
    pub user_title: Option<String>,
    /// The name an agent gave the pane, which shows over the pane's own
    /// title unless the person named it. Only an agent's connection changes
    /// it; a window carries it as the registry has it. Appended in
    /// [`AGENT_NAMES`](crate::terminal_ipc::AGENT_NAMES).
    #[serde(
        default,
        skip_serializing_if = "crate::terminal_ipc::before_agent_names",
        deserialize_with = "super::agent_title"
    )]
    pub agent_title: Option<String>,
    #[serde(default)]
    pub pending_terminal_start: bool,
    pub width_fraction: f32,
    #[serde(with = "wire_kind")]
    pub kind: CardKind,
    pub scope: Option<PathBuf>,
}

impl Pane {
    /// The name the pane shows: the person's, else an agent's, else its own
    /// title. A chat saved before it had one is a new chat. A browser pane is
    /// named by its site: earlier builds saved the page's own title, which is
    /// for the person's tab alone.
    pub fn shown_title(&self) -> &str {
        self.user_title
            .as_deref()
            .or(self.agent_title.as_deref())
            .unwrap_or_else(|| match &self.kind {
                CardKind::Chat(session)
                    if super::is_unnamed_chat(&self.title, session.launch.provider) =>
                {
                    super::NEW_CHAT
                }
                CardKind::Browser(session) => session.site(),
                _ => &self.title,
            })
    }

    pub fn from_card(card: &CardState, scope: Option<PathBuf>) -> Option<Self> {
        (card.existence.is_open() && !card.kind.is_utility()).then(|| Self {
            id: card.id,
            title: card.title.clone(),
            user_title: None,
            agent_title: None,
            pending_terminal_start: false,
            width_fraction: card.width_fraction,
            kind: shared_kind(&card.kind),
            scope,
        })
    }

    pub fn validate(&self) -> Result<(), String> {
        if !self.width_fraction.is_finite() || self.width_fraction <= 0.0 {
            return Err("pane width must be finite and positive".into());
        }
        if self.kind.is_utility() {
            return Err("utility panes belong to the client window".into());
        }
        if self.scope.as_ref().is_some_and(|path| !path.is_absolute()) {
            return Err("pane scope must be an absolute device path".into());
        }
        if let CardKind::Repository(view) = &self.kind
            && let Some(reveal) = view.reveal
        {
            if view.selected_file.is_none() {
                return Err("line reveal requires a selected file".into());
            }
            if reveal.line == 0 {
                return Err("line reveal line numbers count from 1".into());
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct View {
    pub scope: Scope,
    pub revision: u64,
    #[serde(serialize_with = "crate::agent::for_older::known_entries")]
    pub panes: Vec<Pane>,
    /// Retained across reconnects and restarts. An old cache cannot reintroduce
    /// a pane removed from this view.
    pub retired: Vec<CardId>,
    /// Proved source changes arrive with the owning view in a full snapshot
    /// or a scoped read. A cached draft needs the proof along with its pane.
    #[serde(
        default,
        skip_serializing_if = "crate::terminal_ipc::before_resumed_pane_moves",
        deserialize_with = "deserialize_chat_pane_successions"
    )]
    pub chat_pane_successions: Vec<ChatPaneSuccession>,
}

/// One daemon-proved change of allocation on a saved pane.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatPaneSuccession {
    pub pane: CardId,
    pub previous: crate::model::TerminalId,
    pub current: crate::model::TerminalId,
}

fn deserialize_chat_pane_successions<'de, D>(
    deserializer: D,
) -> Result<Vec<ChatPaneSuccession>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    if crate::terminal_ipc::decoding_before(crate::terminal_ipc::RESUMED_PANE_MOVES) {
        return Ok(Vec::new());
    }
    Vec::deserialize(deserializer)
}

/// Current display ownership of one canonical managed pane. This never changes
/// its accepted execution placement, launch directory, or runtime descriptor.
#[derive(Clone, Debug, PartialEq)]
pub struct ManagedDisplay {
    pub scope: Scope,
    /// The saved descriptor is authoritative when present. An unpublished actor
    /// has no pane yet and may use its accepted placement for first adoption.
    pub pane: Option<Pane>,
}

/// Exact surface selected for explicit user activation. The daemon's primary
/// session owns first display; saved canonical membership owns later display.
#[derive(Clone, Debug, PartialEq)]
pub struct ActivationDisplay {
    pub display: ManagedDisplay,
    pub session: crate::agent_execution::HostedSession,
}

/// Resolve against the incoming authoritative snapshot, before local adoption.
/// Canonical identity bounds the lookup; legacy inventory aliases are reconciled
/// separately. A removed, replaced or ambiguous pane grants no fallback authority.
/// A transfer's retired source does not override its one exact current owner.
pub fn managed_display(
    model: &super::WorkspaceModel,
    agent: &crate::agent_execution::Agent,
) -> Option<ManagedDisplay> {
    ManagedDisplayIndex::new(model).resolve(agent)
}

/// Build once per incoming model, then resolve each managed actor in constant
/// time. Repeated agent adoption never rescans every saved pane per actor.
pub struct ManagedDisplayIndex<'a> {
    owners: std::collections::HashMap<CardId, Option<(&'a Scope, &'a Pane)>>,
    retired: std::collections::HashSet<CardId>,
    resources: std::collections::HashMap<
        (u8, crate::model::TerminalId),
        std::collections::HashSet<CardId>,
    >,
}

impl<'a> ManagedDisplayIndex<'a> {
    pub fn new(model: &'a super::WorkspaceModel) -> Self {
        let mut owners = std::collections::HashMap::new();
        let mut retired = std::collections::HashSet::new();
        let mut resources: std::collections::HashMap<_, std::collections::HashSet<CardId>> =
            std::collections::HashMap::new();
        for view in &model.views {
            retired.extend(view.retired.iter().copied());
            for pane in &view.panes {
                if let Some(resource) = pane_resource(&pane.kind) {
                    resources.entry(resource).or_default().insert(pane.id);
                }
                owners
                    .entry(pane.id)
                    .and_modify(|entry| *entry = None)
                    .or_insert(Some((&view.scope, pane)));
            }
        }
        Self {
            owners,
            retired,
            resources,
        }
    }

    /// Shared alias reconciliation may retire an alias before canonical
    /// adoption. Fence replaced/ambiguous canonical evidence without blocking
    /// that existing migration path merely because an alias is present.
    pub fn permits_projection(&self, agent: &crate::agent_execution::Agent, pane: &Pane) -> bool {
        let id = CardId::from_uuid(agent.id.as_uuid());
        let matches = |pane: &Pane| {
            managed_pane_matches(agent, pane)
                || matches!(&pane.kind, CardKind::Terminal(current)
                    if ended_managed_terminal_matches(agent, current))
        };
        if pane.id != id || !matches(pane) {
            return false;
        }
        match self.owners.get(&id) {
            Some(Some((_, saved))) => matches(saved),
            Some(None) => false,
            None => !self.retired.contains(&id),
        }
    }

    pub fn resolve(&self, agent: &crate::agent_execution::Agent) -> Option<ManagedDisplay> {
        let scope = self.scope(agent)?.clone();
        let id = CardId::from_uuid(agent.id.as_uuid());
        let pane = self
            .owners
            .get(&id)
            .and_then(Option::as_ref)
            .map(|(_, pane)| (*pane).clone());
        Some(ManagedDisplay { scope, pane })
    }

    /// Explicit activation supplies an exact current proved counterpart. Saved
    /// membership still owns the surface; an unpublished actor uses this typed
    /// request rather than inferring a session from its original launch surface.
    pub fn resolve_activation(
        &self,
        agent: &crate::agent_execution::Agent,
        requested: &crate::agent_execution::HostedSession,
    ) -> Option<ManagedDisplay> {
        use crate::agent_execution::HostedSession;
        if agent.closed || !requested.has_complete_proof() {
            return None;
        }
        let owned = agent
            .session
            .as_ref()
            .is_some_and(|current| current.same_process(requested))
            || agent.console.as_ref().is_some_and(|current| {
                HostedSession::Terminal(current.clone()).same_process(requested)
            });
        if !owned {
            return None;
        }
        let resource = match requested {
            HostedSession::Chat(session) => (0, session.id),
            HostedSession::Terminal(session) => (1, session.id),
        };
        let scope = self.scope_with_resource(agent, Some(resource))?.clone();
        let id = CardId::from_uuid(agent.id.as_uuid());
        let pane = self
            .owners
            .get(&id)
            .and_then(Option::as_ref)
            .map(|(_, pane)| (*pane).clone());
        Some(ManagedDisplay { scope, pane })
    }

    /// Resolve an untyped notification UUID without guessing a surface from a
    /// launch preference. Both descriptors of a live pair must remain proved.
    pub fn activation_display(
        &self,
        agent: &crate::agent_execution::Agent,
        requested_id: crate::model::TerminalId,
    ) -> Option<ActivationDisplay> {
        use crate::agent_execution::HostedSession;
        let console = agent.console.clone().map(HostedSession::Terminal);
        if agent
            .session
            .iter()
            .chain(console.iter())
            .any(|owner| !owner.has_complete_proof())
        {
            return None;
        }
        let requested = agent
            .session
            .iter()
            .chain(console.iter())
            .find(|owner| owner.id() == requested_id)?;
        let display = self.resolve_activation(agent, requested)?;
        let session = match display.pane.as_ref().map(|pane| &pane.kind) {
            Some(CardKind::Chat(session)) => HostedSession::Chat(session.clone()),
            Some(CardKind::Terminal(session)) => HostedSession::Terminal(session.clone()),
            Some(_) => return None,
            None => agent.session.as_ref().or(console.as_ref())?.clone(),
        };
        if !session.has_complete_proof() {
            return None;
        }
        if display.pane.is_none() {
            // A secondary console can already be shown under an inventory
            // alias even when the requested UUID selects the primary chat.
            // Leave every owned typed alias to shared reconciliation before
            // treating this actor as unpublished. Saved canonical panes above
            // retain authority over their actual surface.
            let canonical = CardId::from_uuid(agent.id.as_uuid());
            for owner in agent.session.iter().chain(console.iter()) {
                let resource = match owner {
                    HostedSession::Chat(session) => (0, session.id),
                    HostedSession::Terminal(session) => (1, session.id),
                };
                if self
                    .resources
                    .get(&resource)
                    .is_some_and(|cards| cards.iter().any(|card| *card != canonical))
                {
                    return None;
                }
            }
            let primary = self.resolve_activation(agent, &session)?;
            if primary.scope != display.scope || primary.pane.is_some() {
                return None;
            }
        }
        Some(ActivationDisplay { display, session })
    }

    pub fn scope<'b>(&self, agent: &'b crate::agent_execution::Agent) -> Option<&'b Scope>
    where
        'a: 'b,
    {
        self.scope_with_resource(agent, None)
    }

    fn scope_with_resource<'b>(
        &self,
        agent: &'b crate::agent_execution::Agent,
        requested: Option<(u8, crate::model::TerminalId)>,
    ) -> Option<&'b Scope>
    where
        'a: 'b,
    {
        use crate::agent_execution::{HostedSession, Surface};
        let id = CardId::from_uuid(agent.id.as_uuid());
        let owner = match self.owners.get(&id) {
            Some(owner) => Some(owner.as_ref()?),
            None => None,
        };
        let resource = if let Some((_, pane)) = owner {
            pane_resource(&pane.kind)?
        } else if let Some(requested) = requested {
            requested
        } else if agent.spec.surface == Surface::Terminal {
            (1, agent.console.as_ref()?.id)
        } else {
            match agent.session.as_ref()? {
                HostedSession::Chat(session) => (0, session.id),
                HostedSession::Terminal(session) => (1, session.id),
            }
        };
        // Leave inventory aliases to their existing reconciliation. Adoption
        // cannot manufacture a second canonical pane for an already shown actor.
        if self
            .resources
            .get(&resource)
            .is_some_and(|cards| cards.iter().any(|card| *card != id))
        {
            return None;
        }
        if let Some((scope, pane)) = owner {
            if !managed_pane_matches(agent, pane) {
                return None;
            }
            return Some(*scope);
        }
        if self.retired.contains(&id) {
            return None;
        }
        Some(&agent.placement)
    }
}

fn pane_resource(kind: &CardKind) -> Option<(u8, crate::model::TerminalId)> {
    match kind {
        CardKind::Chat(session) => Some((0, session.id)),
        CardKind::Terminal(session) => Some((1, session.id)),
        _ => None,
    }
}

/// An observed terminal exit may be displayed without granting live process
/// authority. It must be the terminal the agent was issued; the conversation
/// and transcript it reported while it ran can differ from the agent's copy.
pub fn ended_managed_terminal_matches(
    agent: &crate::agent_execution::Agent,
    current: &crate::model::TerminalSession,
) -> bool {
    use crate::{agent_execution::HostedSession, model::TerminalContinuity};
    let ended = match &current.continuity {
        TerminalContinuity::Exited { .. } => true,
        TerminalContinuity::RelaunchAvailable {
            recipe,
            last_exit: Some(_),
        } => recipe == &current.launch,
        _ => false,
    };
    if !ended {
        return false;
    }
    agent
        .console
        .as_ref()
        .is_some_and(|issued| issued.same_terminal(current))
        || matches!(agent.session.as_ref(), Some(HostedSession::Terminal(issued)) if issued.same_terminal(current))
}

/// An ended automation console is display evidence only: its closed owner may
/// convert it to a saved native read view, never hydrate or relaunch the console.
/// It must be the terminal the agent was issued.
pub fn archived_console_matches(
    agent: &crate::agent_execution::Agent,
    current: &crate::model::TerminalSession,
) -> bool {
    if !agent.closed
        || !matches!(
            agent.origin,
            crate::agent_execution::Origin::Automation { .. }
        )
        || !matches!(
            current.continuity,
            crate::model::TerminalContinuity::Exited { .. }
                | crate::model::TerminalContinuity::RelaunchAvailable {
                    last_exit: Some(_),
                    ..
                }
        )
    {
        return false;
    }
    agent
        .console
        .as_ref()
        .is_some_and(|issued| issued.same_terminal(current))
}

/// Whether `reader` is the saved transcript of a finished run of `agent`. It
/// carries the proof of the daemon that opened it, while its agent keeps the
/// proof of the one that ran it, so the two differ from then on. A reader
/// starts nothing. Only an automation's run is read this way, but once a
/// person opened or answered one, the daemon calls its agent theirs, so the
/// origin can't tell.
///
/// A Codex conversation is `ReconnectOnly` while it runs too, so only the
/// proof tells its reader from the process. Whoever starts or sends from the
/// pane is held to the agent's exact process by the daemon, not by this.
pub fn reads_finished_run(
    agent: &crate::agent_execution::Agent,
    reader: &crate::chat::Session,
) -> bool {
    use crate::agent_execution::HostedSession;
    matches!(&agent.session, Some(HostedSession::Chat(original))
        if reads_finished_chat(original, reader))
}

/// As [`reads_finished_run`], for the process its agent holds.
pub fn reads_finished_chat(original: &crate::chat::Session, reader: &crate::chat::Session) -> bool {
    (original.native_continuity.retains_provider() || original.owns_codex_listener())
        && reader.is_saved_history_projection_of(original)
}

pub(crate) fn managed_pane_matches(agent: &crate::agent_execution::Agent, pane: &Pane) -> bool {
    use crate::agent_execution::{HostedSession, same_chat_process, same_terminal_process};
    if let CardKind::Terminal(current) = &pane.kind
        && archived_console_matches(agent, current)
    {
        return true;
    }
    match &pane.kind {
        CardKind::Chat(current)
            if current
                .proof
                .as_ref()
                .is_some_and(crate::model::HostSessionProof::is_complete) =>
        {
            let Some(HostedSession::Chat(original)) = &agent.session else {
                return false;
            };
            // A stopped pane retains its managed identity while paging the
            // captured transcript under the successor. This grants display
            // membership only; the agent's execution descriptor and accepted
            // run remain unchanged.
            same_chat_process(original, current)
                || reads_finished_run(agent, current)
                || crate::upgrade::floor::display_snapshot().history_replacement(original, current)
        }
        CardKind::Terminal(current)
            if current
                .continuity
                .live_proof()
                .is_some_and(|proof| proof.is_complete()) =>
        {
            matches!(&agent.session, Some(HostedSession::Terminal(issued))
                if same_terminal_process(issued, current))
                || agent
                    .console
                    .as_ref()
                    .is_some_and(|issued| same_terminal_process(issued, current))
        }
        _ => false,
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum TerminalRemovalBasis {
    Worker {
        owner: crate::model::HostSessionProof,
        instance: uuid::Uuid,
    },
    /// Captured before the positive process-absence check, never refreshed
    /// after that check. A replacement reservation or history eviction also
    /// invalidates an absence observation.
    Absent {
        owner: crate::model::HostSessionProof,
        latest_worker: Option<uuid::Uuid>,
        history_epoch: u64,
    },
}

impl TerminalRemovalBasis {
    /// Whether an observation continues the authority captured by Close.
    pub fn follows_captured(&self, captured: Option<&Self>) -> bool {
        match (captured, self) {
            (
                Some(Self::Worker {
                    owner: a,
                    instance: x,
                }),
                Self::Worker {
                    owner: b,
                    instance: y,
                },
            ) => a == b && x == y,
            (
                Some(Self::Worker { owner: a, instance }),
                Self::Absent {
                    owner: b,
                    latest_worker,
                    ..
                },
            ) => a != b || latest_worker == &Some(*instance),
            (Some(existing), next) => existing == next,
            (None, _) => false,
        }
    }
}

/// The authoritative view the person saw when Close began. Revisions alone
/// are insufficient across store conversions, so retain the model watermark too.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CapturedTerminalSource {
    pub registry: uuid::Uuid,
    pub repository: PathBuf,
    pub scope: Scope,
    pub view_revision: u64,
    pub model_sequence: u64,
    /// Boxed so the optional capture does not dominate every receipt and
    /// change that may carry one.
    pub before: Box<Pane>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Change {
    Insert {
        pane: Pane,
        before: Option<CardId>,
    },
    Update {
        before: Pane,
        pane: Pane,
    },
    Transfer {
        id: CardId,
        destination: Scope,
        before: Option<CardId>,
    },
    Remove {
        id: CardId,
    },
    Move {
        id: CardId,
        before: Option<CardId>,
    },
    InsertIfEmpty {
        pane: Pane,
    },
    /// Close consent belongs to this original source, across revision retries.
    /// Explicit administrative Remove retains its current-membership semantics.
    RemoveSource {
        registry: uuid::Uuid,
        repository: PathBuf,
        before: Pane,
        terminal: Option<TerminalRemovalBasis>,
        #[serde(default)]
        capture: Option<CapturedTerminalSource>,
    },
    /// A runtime receipt cannot publish a predecessor's exit over its replacement.
    UpdateTerminalSource {
        before: Pane,
        pane: Pane,
        worker: TerminalRemovalBasis,
    },
}

impl Change {
    /// The pane this change is about.
    pub fn pane_id(&self) -> CardId {
        match self {
            Self::Insert { pane, .. }
            | Self::InsertIfEmpty { pane }
            | Self::Update { pane, .. }
            | Self::UpdateTerminalSource { pane, .. } => pane.id,
            Self::Transfer { id, .. } | Self::Remove { id } | Self::Move { id, .. } => *id,
            Self::RemoveSource { before, .. } => before.id,
        }
    }
}

/// A locally committed Close awaiting its shared workspace receipt.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PendingPaneClose {
    pub registry: uuid::Uuid,
    pub scope: Scope,
    pub revision: u64,
    pub operation: crate::model::OperationId,
    pub change: Change,
    /// The descriptor shown by the registry when it held an explicit fenced
    /// terminal placement. Its worker could not be verified by the window.
    pub placement: Option<Box<Pane>>,
}

impl View {
    /// Stable conversation identity: utilities never displace the first chat.
    pub fn primary_chat(&self) -> Option<CardId> {
        self.panes
            .iter()
            .find(|pane| matches!(pane.kind, CardKind::Chat(_)) && !self.retired.contains(&pane.id))
            .map(|pane| pane.id)
    }

    /// Whether `card` may name this view's channel: its first chat or a
    /// terminal that leads it. The daemon decides which of them does.
    pub fn may_name_channel(&self, card: CardId) -> bool {
        self.primary_chat() == Some(card) || self.leading_terminals().any(|(pane, _)| pane == card)
    }

    /// The open terminals left of the first chat, or all of them without one,
    /// in pane order. An agent in one names the channel before that chat does.
    pub fn leading_terminals(
        &self,
    ) -> impl Iterator<Item = (CardId, &crate::model::TerminalSession)> {
        let chat = self.primary_chat();
        self.panes
            .iter()
            .take_while(move |pane| Some(pane.id) != chat)
            .filter_map(move |pane| self.open_terminal(pane))
    }

    /// The open terminals, in pane order.
    pub fn terminals(&self) -> impl Iterator<Item = (CardId, &crate::model::TerminalSession)> {
        self.panes
            .iter()
            .filter_map(move |pane| self.open_terminal(pane))
    }

    fn open_terminal<'a>(
        &self,
        pane: &'a Pane,
    ) -> Option<(CardId, &'a crate::model::TerminalSession)> {
        match &pane.kind {
            CardKind::Terminal(session) if !self.retired.contains(&pane.id) => {
                Some((pane.id, session))
            }
            _ => None,
        }
    }

    pub fn empty(scope: impl Into<Scope>) -> Self {
        Self {
            scope: scope.into(),
            revision: 0,
            panes: Vec::new(),
            retired: Vec::new(),
            chat_pane_successions: Vec::new(),
        }
    }

    /// Apply the same proved source change that the registry persisted.
    pub(super) fn record_chat_pane_succession(&mut self, succession: ChatPaneSuccession) {
        self.chat_pane_successions.retain_mut(|held| {
            if held.pane != succession.pane {
                return true;
            }
            if held.current == succession.previous {
                held.current = succession.current;
            }
            held.current == succession.current
        });
        if !self.chat_pane_successions.contains(&succession) {
            self.chat_pane_successions.push(succession);
            self.chat_pane_successions
                .sort_unstable_by_key(|held| (held.pane, held.previous));
        }
    }

    /// Whether an update from `before` to `pane` has to be refused because the
    /// source it changes moved on. Revision-only retries must not replay an old
    /// source over a successor or undo host-owned start/location changes. A
    /// result that already holds replays nothing: windows reopening together
    /// all report the same attachment.
    pub fn source_update_conflicts(&self, before: &Pane, pane: &Pane) -> bool {
        let holds = |source: &Pane| {
            self.panes
                .iter()
                .any(|current| current.id == source.id && !updates_source(current, source))
        };
        updates_source(before, pane) && !holds(before) && !holds(pane)
    }

    /// Whether a typed view change conflicts with the pane's current source.
    ///
    /// Worker-fenced [`Change::UpdateTerminalSource`] edits carry only
    /// self-reported runtime fields (`continuity`, `resume_hint`,
    /// `transcript_path`) for one terminal identity, so independent updates to
    /// distinct fields merge three-way instead of conflicting. Unfenced
    /// [`Change::Update`] edits keep exact whole-source conflict checks.
    pub fn change_source_conflicts(&self, change: &Change) -> bool {
        match change {
            Change::Update { before, pane } => self.source_update_conflicts(before, pane),
            Change::UpdateTerminalSource { before, pane, .. } => {
                if !updates_source(before, pane) {
                    return false;
                }
                let Some(current) = self.panes.iter().find(|current| current.id == before.id)
                else {
                    return true;
                };
                terminal_source_update_conflicts(before, pane, current)
            }
            _ => false,
        }
    }

    /// Typed changes preserve unrelated edits; the daemon fences them with the
    /// view revision and records operation IDs before acknowledging them.
    pub fn apply(&mut self, change: &Change) -> Result<bool, String> {
        let previous = self.panes.clone();
        let retired = self.retired.len();
        match change {
            Change::InsertIfEmpty { pane } => {
                pane.validate()?;
                if self.panes.is_empty() && !self.retired.contains(&pane.id) {
                    self.panes.push(pane.clone());
                }
            }
            Change::Insert { pane, before } => {
                pane.validate()?;
                if !self.retired.contains(&pane.id)
                    && !self.panes.iter().any(|item| item.id == pane.id)
                {
                    let index = self.position(*before);
                    self.panes.insert(index, pane.clone());
                }
            }
            Change::Update { before, pane } | Change::UpdateTerminalSource { before, pane, .. } => {
                if before.id != pane.id {
                    return Err("pane identity cannot change".into());
                }
                pane.validate()?;
                if let Some(existing) = self.panes.iter_mut().find(|item| item.id == pane.id) {
                    if before.title != pane.title {
                        existing.title = pane.title.clone();
                    }
                    if before.user_title != pane.user_title {
                        existing.user_title = pane.user_title.clone();
                    }
                    if before.agent_title != pane.agent_title {
                        existing.agent_title = pane.agent_title.clone();
                    }
                    if before.pending_terminal_start != pane.pending_terminal_start {
                        existing.pending_terminal_start = pane.pending_terminal_start;
                    }
                    if before.width_fraction != pane.width_fraction {
                        existing.width_fraction = pane.width_fraction;
                    }
                    if before.kind != pane.kind {
                        existing.kind = if matches!(change, Change::UpdateTerminalSource { .. }) {
                            merged_terminal_source_kind(&before.kind, &pane.kind, &existing.kind)
                        } else {
                            merged_kind(&before.kind, &pane.kind, &existing.kind)
                        };
                    }
                    if before.scope != pane.scope {
                        existing.scope = pane.scope.clone();
                    }
                }
            }
            Change::Transfer { .. } => {
                return Err("a transfer must be applied to both views atomically".into());
            }
            Change::Remove { id } => {
                self.panes.retain(|pane| pane.id != *id);
                if !self.retired.contains(id) {
                    self.retired.push(*id);
                }
            }
            Change::RemoveSource { before, .. } => {
                let mut sources = self.panes.iter().filter(|pane| pane.id == before.id);
                if !sources
                    .next()
                    .is_some_and(|pane| same_removal_source(before, pane))
                    || sources.next().is_some()
                {
                    return Err(REMOVAL_SOURCE_CONFLICT.into());
                }
                self.panes.retain(|pane| pane.id != before.id);
                if !self.retired.contains(&before.id) {
                    self.retired.push(before.id);
                }
            }
            Change::Move { id, before } => {
                if before != &Some(*id)
                    && let Some(index) = self.panes.iter().position(|pane| pane.id == *id)
                {
                    let pane = self.panes.remove(index);
                    let index = self.position(*before);
                    self.panes.insert(index, pane);
                }
            }
        }
        self.chat_pane_successions.retain(|source| {
            self.panes.iter().any(|pane| {
                pane.id == source.pane
                    && matches!(&pane.kind, CardKind::Chat(chat) if chat.id == source.current)
            })
        });
        Ok(self.panes != previous || self.retired.len() != retired)
    }

    fn position(&self, before: Option<CardId>) -> usize {
        before
            .and_then(|id| self.panes.iter().position(|pane| pane.id == id))
            .unwrap_or(self.panes.len())
    }
}

/// Compare two local projections. This is invoked only for local changes;
/// adopting a host snapshot resets the projection baseline first.
/// Whether going from `before` to `pane` changes more than presentation. A
/// chat draft's chosen model and effort are not its source: they decide
/// nothing the draft runs until its first message, and are merged on their own.
pub fn updates_source(before: &Pane, pane: &Pane) -> bool {
    !same_source_kind(&before.kind, &pane.kind)
        || before.pending_terminal_start != pane.pending_terminal_start
        || before.scope != pane.scope
}

/// Whether `a` and `b` are the same source, apart from a chat draft's chosen
/// model and effort or an editor pane's one-shot line reveal request.
pub fn same_source_kind(a: &CardKind, b: &CardKind) -> bool {
    match (a, b) {
        (CardKind::Chat(a), CardKind::Chat(b)) => same_chat_source(a, b),
        (CardKind::Repository(a), CardKind::Repository(b)) => same_repository_source(a, b),
        (a, b) => a == b,
    }
}

/// Whether `a` and `b` are the same repository/editor source apart from a
/// one-shot line reveal request. Destructured so a new field must choose a side.
fn same_repository_source(
    a: &crate::model::RepositoryView,
    b: &crate::model::RepositoryView,
) -> bool {
    let crate::model::RepositoryView {
        project,
        repository,
        worktree,
        selected_file,
        reveal: _,
    } = a;
    *project == b.project
        && *repository == b.repository
        && *worktree == b.worktree
        && *selected_file == b.selected_file
}

/// Whether `a` and `b` are repository/editor panes showing the same file in the
/// same repository and worktree, ignoring per-window `project` identity and any
/// one-shot `reveal` request.
pub fn same_editor_file(a: &CardKind, b: &CardKind) -> bool {
    let (CardKind::Repository(a), CardKind::Repository(b)) = (a, b) else {
        return false;
    };
    let crate::model::RepositoryView {
        project: _,
        repository,
        worktree,
        selected_file,
        reveal: _,
    } = a;
    *repository == b.repository && *worktree == b.worktree && *selected_file == b.selected_file
}

/// Whether `a` and `b` are the same chat apart from the model and effort
/// chosen for its draft. Destructured so that a new field has to be placed
/// on one side or the other.
fn same_chat_source(a: &crate::chat::Session, b: &crate::chat::Session) -> bool {
    let crate::chat::Session {
        id,
        launch:
            crate::chat::Launch {
                provider,
                recipe,
                session_id,
                draft_model: _,
            },
        proof,
        terminal,
        owned_codex_listener,
        native_continuity,
    } = a;
    *id == b.id
        && *provider == b.launch.provider
        && *recipe == b.launch.recipe
        && *session_id == b.launch.session_id
        && *proof == b.proof
        && *terminal == b.terminal
        && *owned_codex_listener == b.owned_codex_listener
        && *native_continuity == b.native_continuity
}

/// The kind a pane holds after an update from `before` to `pane` reaches it
/// holding `current`.
///
/// Another window may have changed `current` since the writer saw `before`,
/// and only a source the writer did not change is free to have moved on (see
/// [`View::source_update_conflicts`]). A chat draft's chosen model and effort
/// are merged apart from the rest of its launch, the latest writer of each
/// winning, so a window that changes the draft's permissions or account
/// without having seen another window's choice yet keeps that choice, and a
/// choice made meanwhile keeps the other window's permissions.
fn merged_kind(before: &CardKind, pane: &CardKind, current: &CardKind) -> CardKind {
    if let (CardKind::Repository(before), CardKind::Repository(pane)) = (before, pane) {
        if same_repository_source(before, pane) {
            // Only the one-shot line reveal changed. It applies only while the
            // pane still shows the same file and has not already moved to a
            // newer reveal; stale reveal-clearing or superseded updates never
            // erase a newer reveal or revert navigation to another file.
            let CardKind::Repository(current) = current else {
                return current.clone();
            };
            if !same_repository_source(pane, current) {
                return CardKind::Repository(current.clone());
            }
            let mut merged = current.clone();
            if pane.reveal.is_some() && before.reveal == current.reveal {
                merged.reveal = pane.reveal;
            }
            return CardKind::Repository(merged);
        }
        let mut merged = pane.clone();
        // Moving to another file never carries the previous file's reveal.
        if before.reveal == pane.reveal {
            merged.reveal = None;
        }
        // A writer converging on the file the pane already shows with no reveal
        // keeps any reveal already asked for that file.
        if let CardKind::Repository(current) = current
            && same_repository_source(&merged, current)
            && merged.reveal.is_none()
        {
            merged.reveal = current.reveal;
        }
        return CardKind::Repository(merged);
    }
    let (CardKind::Chat(before), CardKind::Chat(pane)) = (before, pane) else {
        return pane.clone();
    };
    // A change composed before the provider named this exact conversation
    // still applies its layout and title. The pane keeps the confirmed identity.
    if let CardKind::Chat(current) = current
        && crate::chat::is_first_stable_identity_update(pane, current)
    {
        return CardKind::Chat(current.clone());
    }
    let chosen = &pane.launch.draft_model;
    if same_chat_source(before, pane) {
        // Only the choice changed. It is made for the draft the pane still
        // holds, whatever else changed meanwhile, or for nothing: not for a
        // conversation that started or replaced it, nor a pane that is no
        // longer a chat.
        let CardKind::Chat(current) = current else {
            return current.clone();
        };
        let mut merged = current.clone();
        if chosen
            .as_ref()
            .map_or(current.id == pane.id, |chosen| chosen.applies_to(current))
        {
            merged.launch.draft_model = chosen.clone();
        }
        return CardKind::Chat(merged);
    }
    let mut merged = pane.clone();
    // A choice that applies to nothing is no choice: one the writer dropped
    // as moot is no change of its own.
    fn applicable(session: &crate::chat::Session) -> Option<&crate::model::ChatDraftModel> {
        session
            .launch
            .draft_model
            .as_deref()
            .filter(|chosen| chosen.applies_to(session))
    }
    if applicable(before) == applicable(pane)
        && let CardKind::Chat(current) = current
    {
        // The writer did not change the choice, so the pane keeps the one it
        // holds now, unless that was made for another draft than this still
        // is. The writer's own is then as good: a clone's copied choice,
        // which applies to nothing, stays as saved.
        match &current.launch.draft_model {
            Some(theirs) if !theirs.applies_to(&merged) => {}
            theirs => merged.launch.draft_model = theirs.clone(),
        }
    }
    CardKind::Chat(merged)
}

fn terminal_source_update_conflicts(before: &Pane, pane: &Pane, current: &Pane) -> bool {
    if before.id != pane.id
        || current.id != before.id
        || before.pending_terminal_start != pane.pending_terminal_start
        || current.pending_terminal_start != before.pending_terminal_start
        || before.scope != pane.scope
        || current.scope != before.scope
    {
        return updates_source(current, before) && updates_source(current, pane);
    }
    let (
        CardKind::Terminal(before_terminal),
        CardKind::Terminal(pane_terminal),
        CardKind::Terminal(current_terminal),
    ) = (&before.kind, &pane.kind, &current.kind)
    else {
        return updates_source(current, before) && updates_source(current, pane);
    };
    if !before_terminal.same_terminal(pane_terminal)
        || !before_terminal.same_terminal(current_terminal)
    {
        return true;
    }
    // Uncontested transitions (including cold-boot / recovery adoption gaining
    // or updating a live_proof) and idempotent echoes never conflict.
    if !updates_source(current, before) || !updates_source(current, pane) {
        return false;
    }
    // Live proofs fence worker generations: a replacement incarnation always conflicts.
    if !current_terminal
        .continuity
        .live_proof()
        .is_none_or(|proof| before_terminal.continuity.live_proof() == Some(proof))
        || !pane_terminal
            .continuity
            .live_proof()
            .is_none_or(|proof| before_terminal.continuity.live_proof() == Some(proof))
    {
        return true;
    }
    let continuity_ok = before_terminal.continuity == pane_terminal.continuity
        || current_terminal.continuity == before_terminal.continuity
        || current_terminal.continuity == pane_terminal.continuity;
    let hint_ok = before_terminal.resume_hint == pane_terminal.resume_hint
        || current_terminal.resume_hint == before_terminal.resume_hint
        || current_terminal.resume_hint == pane_terminal.resume_hint;
    let transcript_ok = before_terminal.transcript_path == pane_terminal.transcript_path
        || current_terminal.transcript_path == before_terminal.transcript_path
        || current_terminal.transcript_path == pane_terminal.transcript_path;
    !(continuity_ok && hint_ok && transcript_ok)
}

fn merged_terminal_source_kind(before: &CardKind, pane: &CardKind, current: &CardKind) -> CardKind {
    let (
        CardKind::Terminal(before_terminal),
        CardKind::Terminal(pane_terminal),
        CardKind::Terminal(current_terminal),
    ) = (before, pane, current)
    else {
        return merged_kind(before, pane, current);
    };
    if !before_terminal.same_terminal(pane_terminal)
        || !before_terminal.same_terminal(current_terminal)
    {
        return pane.clone();
    }
    let mut merged = current_terminal.clone();
    if before_terminal.continuity != pane_terminal.continuity {
        merged.continuity = pane_terminal.continuity.clone();
    }
    if before_terminal.resume_hint != pane_terminal.resume_hint {
        merged.resume_hint = pane_terminal.resume_hint.clone();
    }
    if before_terminal.transcript_path != pane_terminal.transcript_path {
        merged.transcript_path = pane_terminal.transcript_path.clone();
    }
    CardKind::Terminal(merged)
}

/// Presentation edits do not renew Close consent. An original terminal may
/// finish, report a newer conversation hint or transcript path, and a native
/// conversation may stop, without becoming a successor.
pub fn same_removal_source(before: &Pane, current: &Pane) -> bool {
    before.id == current.id
        && before.scope == current.scope
        && before.pending_terminal_start == current.pending_terminal_start
        && match (&before.kind, &current.kind) {
            (CardKind::Terminal(before), CardKind::Terminal(current)) => {
                before.same_terminal(current)
                    && current
                        .continuity
                        .live_proof()
                        .is_none_or(|proof| before.continuity.live_proof() == Some(proof))
            }
            (CardKind::Chat(before), CardKind::Chat(current)) => {
                let mut comparable = current.clone();
                comparable.native_continuity = before.native_continuity.clone();
                // A model chosen for the draft meanwhile is not a new source.
                comparable.launch.draft_model = before.launch.draft_model.clone();
                comparable == *before
            }
            (CardKind::Repository(_), CardKind::Repository(_)) => {
                // A one-shot line reveal asked meanwhile is not a new source.
                same_editor_file(&before.kind, &current.kind)
            }
            (before, current) => shared_kind(before) == shared_kind(current),
        }
}

pub fn removal_source_current(
    model: &super::WorkspaceModel,
    scope: &Scope,
    change: &Change,
) -> bool {
    let Change::RemoveSource { before, .. } = change else {
        return false;
    };
    let mut owners = model.views.iter().flat_map(|view| {
        view.panes
            .iter()
            .filter(move |pane| pane.id == before.id)
            .map(move |pane| (&view.scope, pane))
    });
    let owner = owners.next();
    owners.next().is_none() && removal_source_holds(model, scope, change, owner)
}

/// Whether `current`, the one pane holding the card, is the source a removal
/// captured, in the registry and project the removal was captured under.
pub fn removal_source_holds(
    model: &super::WorkspaceModel,
    scope: &Scope,
    change: &Change,
    current: Option<(&Scope, &Pane)>,
) -> bool {
    let Change::RemoveSource {
        registry,
        repository,
        before,
        ..
    } = change
    else {
        return false;
    };
    let owner = match scope {
        Scope::Channel(id) => model.channel(*id).map(|channel| &channel.repository),
        Scope::Worktree { repository, .. } => Some(repository),
    };
    if *registry == super::NO_REGISTRY
        || *registry != model.identity
        || owner != Some(repository)
        || !model
            .projects
            .iter()
            .any(|project| &project.repository == repository)
    {
        return false;
    }
    current.is_some_and(|(current_scope, pane)| {
        current_scope == scope && same_removal_source(before, pane)
    })
}

/// Exact cleanup can retire the original pane before its UI reply arrives.
/// A successor or transfer with the same card ID is never an acknowledgement.
pub fn removal_source_retired(
    model: &super::WorkspaceModel,
    scope: &Scope,
    change: &Change,
) -> bool {
    let Change::RemoveSource {
        registry,
        repository,
        before,
        ..
    } = change
    else {
        return false;
    };
    *registry != super::NO_REGISTRY
        && model.identity == *registry
        && match scope {
            Scope::Channel(id) => model
                .channel(*id)
                .is_some_and(|channel| &channel.repository == repository),
            Scope::Worktree {
                repository: owner, ..
            } => owner == repository,
        }
        && model
            .projects
            .iter()
            .any(|project| &project.repository == repository)
        && !model
            .views
            .iter()
            .any(|view| view.panes.iter().any(|pane| pane.id == before.id))
        && model
            .views
            .iter()
            .any(|view| &view.scope == scope && view.retired.contains(&before.id))
}

pub fn changes(previous: &[Pane], desired: &[Pane]) -> Vec<Change> {
    let mut changes = Vec::new();
    let mut working = previous.to_vec();
    for pane in previous {
        if !desired.iter().any(|item| item.id == pane.id) {
            changes.push(Change::Remove { id: pane.id });
            working.retain(|item| item.id != pane.id);
        }
    }
    for (index, pane) in desired.iter().enumerate() {
        match working.iter().position(|item| item.id == pane.id) {
            None => {
                let before = working.get(index).map(|item| item.id);
                changes.push(Change::Insert {
                    pane: pane.clone(),
                    before,
                });
                working.insert(index.min(working.len()), pane.clone());
            }
            Some(current) => {
                if working[current] != *pane {
                    changes.push(Change::Update {
                        before: working[current].clone(),
                        pane: pane.clone(),
                    });
                    working[current] = pane.clone();
                }
                if current != index {
                    let item = working.remove(current);
                    let before = working.get(index).map(|item| item.id);
                    changes.push(Change::Move {
                        id: pane.id,
                        before,
                    });
                    working.insert(index.min(working.len()), item);
                }
            }
        }
    }
    changes
}

/// Strip presentation coordinates and per-window project identities.
pub fn shared_kind(kind: &CardKind) -> CardKind {
    let mut kind = kind.clone();
    match &mut kind {
        CardKind::Browser(session) => {
            session.scroll_x = 0.0;
            session.scroll_y = 0.0;
        }
        CardKind::Repository(view) => {
            view.project = crate::model::ProjectId::from_uuid(uuid::Uuid::nil());
        }
        _ => {}
    }
    kind
}

/// Whether `shared_kind(local) == *shared`, without copying `local`.
pub fn is_shared_kind(local: &CardKind, shared: &CardKind) -> bool {
    use crate::model::{BrowserSession, RepositoryView};
    // The kinds `shared_kind` rewrites are compared field by field, each
    // rewritten field against what it is rewritten to.
    match (local, shared) {
        (CardKind::Browser(local), CardKind::Browser(shared)) => {
            let BrowserSession {
                id,
                current_url,
                history,
                history_index,
                scroll_x: _,
                scroll_y: _,
                fidelity,
            } = local;
            *id == shared.id
                && *current_url == shared.current_url
                && *history == shared.history
                && *history_index == shared.history_index
                && shared.scroll_x == 0.0
                && shared.scroll_y == 0.0
                && *fidelity == shared.fidelity
        }
        (CardKind::Repository(local), CardKind::Repository(shared)) => {
            let RepositoryView {
                project: _,
                repository,
                worktree,
                selected_file,
                reveal,
            } = local;
            shared.project == crate::model::ProjectId::from_uuid(uuid::Uuid::nil())
                && *repository == shared.repository
                && *worktree == shared.worktree
                && *selected_file == shared.selected_file
                && *reveal == shared.reveal
        }
        (CardKind::Browser(_) | CardKind::Repository(_), _) => false,
        _ => local == shared,
    }
}

/// Apply an optimistic transfer across projections before its host reply.
pub fn transfer(
    views: &mut [View],
    source: &Scope,
    id: CardId,
    destination: &Scope,
    before: Option<CardId>,
) -> Result<(), String> {
    if source == destination {
        return Ok(());
    }
    let (Some(source), Some(target)) = (
        views.iter().position(|view| &view.scope == source),
        views.iter().position(|view| &view.scope == destination),
    ) else {
        return Ok(());
    };
    let Some(pane) = views[source]
        .panes
        .iter()
        .find(|pane| pane.id == id)
        .cloned()
    else {
        return Ok(());
    };
    let successions = views[source]
        .chat_pane_successions
        .iter()
        .copied()
        .filter(|held| held.pane == id)
        .collect::<Vec<_>>();
    views[target].retired.retain(|retired| *retired != id);
    views[target].apply(&Change::Insert { pane, before })?;
    views[target].chat_pane_successions.extend(successions);
    views[target]
        .chat_pane_successions
        .sort_unstable_by_key(|held| (held.pane, held.previous));
    views[source].apply(&Change::Remove { id })?;
    Ok(())
}

/// CardKind's tagged JSON belongs to the session store. The IPC codec needs an
/// externally tagged enum and every optional field present in its tuple.
mod wire_kind {
    use super::*;
    use crate::model::{
        BrowserSession, LineReveal, ProjectId, PullRequestView, RepositoryView, TerminalSession,
    };
    /// Reads the line a source from before
    /// [`FILE_OPENS`](crate::terminal_ipc::FILE_OPENS) never encoded.
    fn reveal<'de, D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<LineReveal>, D::Error> {
        if crate::terminal_ipc::decoding_before(crate::terminal_ipc::FILE_OPENS) {
            return Ok(None);
        }
        Option::deserialize(deserializer)
    }
    #[derive(Serialize, Deserialize)]
    enum Kind {
        Terminal(TerminalSession),
        Chat(crate::chat::Session),
        Browser(BrowserSession),
        PullRequests {
            repository: PathBuf,
            selected_number: Option<u64>,
            file_panel_width: Option<u16>,
            file_panel_collapsed: Option<bool>,
        },
        Repository {
            project: ProjectId,
            repository: PathBuf,
            worktree: PathBuf,
            #[serde(with = "crate::selected_file_path")]
            selected_file: Option<PathBuf>,
            /// Appended in [`FILE_OPENS`](crate::terminal_ipc::FILE_OPENS).
            #[serde(
                default,
                skip_serializing_if = "crate::terminal_ipc::before_file_opens",
                deserialize_with = "reveal"
            )]
            reveal: Option<LineReveal>,
        },
        Settings,
        Accounts,
        Automations,
        Work,
    }
    pub(super) fn serialize<S: serde::Serializer>(
        kind: &CardKind,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        if serializer.is_human_readable() {
            return kind.serialize(serializer);
        }
        let kind = match kind {
            CardKind::Terminal(session) => Kind::Terminal(session.clone()),
            CardKind::Chat(session) => Kind::Chat(session.clone()),
            CardKind::Browser(session) => Kind::Browser(session.clone()),
            CardKind::PullRequests(view) => Kind::PullRequests {
                repository: view.repository.clone(),
                selected_number: view.selected_number,
                file_panel_width: view.file_panel_width,
                file_panel_collapsed: view.file_panel_collapsed,
            },
            CardKind::Repository(view) => Kind::Repository {
                project: view.project,
                repository: view.repository.clone(),
                worktree: view.worktree.clone(),
                selected_file: view.selected_file.clone(),
                reveal: view.reveal,
            },
            CardKind::Settings => Kind::Settings,
            CardKind::Accounts => Kind::Accounts,
            CardKind::Automations => Kind::Automations,
            CardKind::Work => Kind::Work,
        };
        kind.serialize(serializer)
    }
    pub(super) fn deserialize<'de, D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> Result<CardKind, D::Error> {
        if deserializer.is_human_readable() {
            return CardKind::deserialize(deserializer);
        }
        Ok(match Kind::deserialize(deserializer)? {
            Kind::Terminal(session) => CardKind::Terminal(session),
            Kind::Chat(session) => CardKind::Chat(session),
            Kind::Browser(session) => CardKind::Browser(session),
            Kind::PullRequests {
                repository,
                selected_number,
                file_panel_width,
                file_panel_collapsed,
            } => CardKind::PullRequests(PullRequestView {
                repository,
                selected_number,
                file_panel_width,
                file_panel_collapsed,
            }),
            Kind::Repository {
                project,
                repository,
                worktree,
                selected_file,
                reveal,
            } => CardKind::Repository(RepositoryView {
                project,
                repository,
                worktree,
                selected_file,
                reveal,
            }),
            Kind::Settings => CardKind::Settings,
            Kind::Accounts => CardKind::Accounts,
            Kind::Automations => CardKind::Automations,
            Kind::Work => CardKind::Work,
        })
    }
}

#[cfg(all(test, not(any(feature = "host", feature = "ui"))))]
mod wire_tests {
    use super::*;
    use crate::model::*;

    #[test]
    fn equal_scopes_hash_alike_and_checkouts_of_one_name_apart() {
        use std::hash::{BuildHasher, RandomState};
        let hasher = RandomState::new();
        let hash = |path: &str| {
            let scope = Scope::Worktree {
                repository: "/work/app".into(),
                path: path.into(),
            };
            (hasher.hash_one(&scope), scope)
        };
        let checkout = hash("/checkouts/1f/app");
        assert_eq!(checkout, hash("/checkouts//1f/./app/"));
        assert_ne!(checkout.0, hash("/checkouts/2e/app").0);
        assert_ne!(checkout.0, hash("/checkouts/1f/web").0);
    }

    #[test]
    fn a_missing_capture_cannot_acquire_a_later_absence_stamp() {
        let later = TerminalRemovalBasis::Absent {
            owner: crate::model::HostSessionProof {
                host_session_id: "fixture".into(),
                boot_id: "boot".into(),
                host_incarnation: "incarnation".into(),
            },
            latest_worker: Some(uuid::Uuid::new_v4()),
            history_epoch: 0,
        };
        assert!(
            !later.follows_captured(None),
            "a replacement that finished before the delayed probe is still a replacement"
        );
    }

    #[test]
    fn shared_kind_comparison_reads_kinds_as_they_are_shared() {
        let browser = BrowserSession {
            id: BrowserId::new(),
            current_url: "https://example.com".parse().unwrap(),
            history: vec!["https://example.com".parse().unwrap()],
            history_index: 0,
            scroll_x: 12.,
            scroll_y: 40.,
            fidelity: BrowserRestoreFidelity::UrlOnly,
        };
        let repository = RepositoryView {
            project: ProjectId::new(),
            repository: "/repo".into(),
            worktree: "/repo/wt".into(),
            selected_file: None,
            reveal: None,
        };
        // Each kind as it is, as it is shared, and with one field changed.
        let mut kinds = vec![CardKind::Work];
        let browsers = [
            browser.clone(),
            BrowserSession {
                scroll_x: 0.,
                scroll_y: 0.,
                ..browser.clone()
            },
            BrowserSession {
                id: BrowserId::new(),
                ..browser.clone()
            },
            BrowserSession {
                current_url: "https://example.org".parse().unwrap(),
                ..browser.clone()
            },
            BrowserSession {
                history: vec![],
                ..browser.clone()
            },
            BrowserSession {
                history_index: 1,
                ..browser.clone()
            },
            BrowserSession {
                fidelity: BrowserRestoreFidelity::HistoryAndScroll,
                ..browser.clone()
            },
        ];
        let repositories = [
            repository.clone(),
            RepositoryView {
                project: ProjectId::from_uuid(uuid::Uuid::nil()),
                ..repository.clone()
            },
            RepositoryView {
                repository: "/other".into(),
                ..repository.clone()
            },
            RepositoryView {
                worktree: "/repo/other".into(),
                ..repository.clone()
            },
            RepositoryView {
                selected_file: Some("src/lib.rs".into()),
                ..repository.clone()
            },
        ];
        kinds.extend(browsers.into_iter().map(CardKind::Browser));
        kinds.extend(repositories.into_iter().map(CardKind::Repository));
        kinds.extend(kinds.clone().iter().map(shared_kind));
        for local in &kinds {
            for shared in &kinds {
                assert_eq!(
                    is_shared_kind(local, shared),
                    shared_kind(local) == *shared,
                    "{local:?} against {shared:?}"
                );
            }
        }
        let scrolled = CardKind::Browser(browser);
        assert!(is_shared_kind(&scrolled, &shared_kind(&scrolled)));
        assert!(
            !is_shared_kind(&scrolled, &scrolled),
            "scroll is not shared"
        );
    }

    #[test]
    fn delayed_close_does_not_remove_a_replacement_source() {
        let original = Pane {
            id: CardId::new(),
            title: "original".into(),
            user_title: None,
            agent_title: None,
            pending_terminal_start: false,
            width_fraction: 0.5,
            scope: None,
            kind: CardKind::Browser(BrowserSession {
                id: BrowserId::new(),
                current_url: "https://example.com".parse().unwrap(),
                history: vec![],
                history_index: 0,
                scroll_x: 0.,
                scroll_y: 0.,
                fidelity: BrowserRestoreFidelity::UrlOnly,
            }),
        };
        let removal = Change::RemoveSource {
            registry: uuid::Uuid::new_v4(),
            repository: "/repo".into(),
            before: original.clone(),
            terminal: None,
            capture: None,
        };
        let mut replacement = original.clone();
        if let CardKind::Browser(browser) = &mut replacement.kind {
            browser.id = BrowserId::new();
        }
        let mut view = View::empty(ChannelId::new());
        view.panes = vec![replacement.clone()];
        assert!(
            view.apply(&removal).is_err(),
            "queued Close must refuse its replaced source"
        );
        assert_eq!(view.panes, vec![replacement]);
        assert!(view.retired.is_empty());
    }

    #[test]
    fn nonempty_views_round_trip_through_ipc_and_persistent_json() {
        use std::os::unix::ffi::OsStringExt;
        let recipe = LaunchRecipe {
            program: "/bin/sh".into(),
            arguments: vec![],
            working_directory: "/repo".into(),
            environment: Default::default(),
            unset_environment: Default::default(),
        };
        let terminal = TerminalSession {
            id: TerminalId::new(),
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            launch: recipe.clone(),
            transcript_path: None,
            resume_hint: None,
            continuity: TerminalContinuity::RelaunchAvailable {
                recipe,
                last_exit: None,
            },
        };
        let kinds = vec![
            CardKind::Terminal(terminal),
            CardKind::Browser(BrowserSession {
                id: BrowserId::new(),
                current_url: "https://example.com".parse().unwrap(),
                history: vec![],
                history_index: 0,
                scroll_x: 0.,
                scroll_y: 0.,
                fidelity: BrowserRestoreFidelity::UrlOnly,
            }),
            CardKind::Repository(RepositoryView {
                project: ProjectId::new(),
                repository: "/repo/.git".into(),
                worktree: "/repo".into(),
                selected_file: None,
                reveal: None,
            }),
            CardKind::Repository(RepositoryView {
                project: ProjectId::new(),
                repository: "/repo/.git".into(),
                worktree: "/repo".into(),
                selected_file: Some(PathBuf::from(std::ffi::OsString::from_vec(
                    b"raw-\xff.txt".to_vec(),
                ))),
                reveal: None,
            }),
            CardKind::PullRequests(PullRequestView {
                repository: "/repo/.git".into(),
                selected_number: None,
                file_panel_width: None,
                file_panel_collapsed: None,
            }),
        ];
        for kind in kinds {
            let pane = Pane {
                id: CardId::new(),
                title: "pane".into(),
                user_title: None,
                agent_title: None,
                pending_terminal_start: false,
                width_fraction: 0.5,
                kind,
                scope: None,
            };
            let edit = crate::workspace_model::ModelEdit::SeedView {
                scope: Scope::Channel(ChannelId::new()),
                panes: vec![pane.clone()],
                closed: vec![],
            };
            let bytes = postcard::to_allocvec(&edit).unwrap();
            assert_eq!(
                postcard::from_bytes::<crate::workspace_model::ModelEdit>(&bytes).unwrap(),
                edit
            );
            assert_eq!(
                serde_json::from_str::<Pane>(&serde_json::to_string(&pane).unwrap()).unwrap(),
                pane
            );
        }
    }
}

/// A discovery observation and a shared pane can arrive in either order.
/// They identify one actor even when an old client minted another card ID.
pub fn same_resource(left: &CardKind, right: &CardKind) -> bool {
    match (left, right) {
        (CardKind::Terminal(a), CardKind::Terminal(b)) => a.id == b.id,
        (CardKind::Chat(a), CardKind::Chat(b)) => a.id == b.id,
        (CardKind::Browser(a), CardKind::Browser(b)) => a.id == b.id,
        _ => false,
    }
}

#[cfg(all(test, not(any(feature = "host", feature = "ui"))))]
mod managed_display_tests {
    use super::*;
    use crate::{
        agent::Provider,
        agent_execution::{Agent, HostedSession, Origin, Spec, Surface, Target},
        model::*,
    };

    fn fixture() -> (Agent, Pane, Pane) {
        let proof = HostSessionProof {
            host_session_id: HostSessionId::new("display-host"),
            boot_id: BootId::new("display-boot"),
            host_incarnation: HostIncarnation::new("display-incarnation"),
        };
        let recipe = LaunchRecipe {
            program: "claude".into(),
            arguments: vec![],
            working_directory: "/execution/cwd".into(),
            environment: Default::default(),
            unset_environment: Default::default(),
        };
        let console = TerminalSession {
            id: TerminalId::new(),
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            launch: recipe.clone(),
            transcript_path: None,
            resume_hint: None,
            continuity: TerminalContinuity::Live {
                host_session_id: proof.host_session_id.clone(),
                boot_id: proof.boot_id.clone(),
                host_incarnation: proof.host_incarnation.clone(),
            },
        };
        let native = crate::chat::Session {
            id: console.id,
            launch: crate::chat::Launch {
                provider: Provider::Claude,
                session_id: Some("existing-conversation".into()),
                recipe,
                draft_model: None,
            },
            proof: Some(proof),
            terminal: None,
            owned_codex_listener: None,
            native_continuity: Default::default(),
        };
        let placement = Scope::Channel(ChannelId::new());
        let agent = Agent {
            id: AgentId::new(),
            name: None,
            origin: Origin::User,
            spec: Spec {
                provider: Provider::Claude,
                account: None,
                target: Target {
                    repository: "/execution/.git".into(),
                    directory: "/execution/cwd".into(),
                    placement: Some(placement.clone()),
                },
                surface: Surface::Chat,
                model: None,
                permission_mode: None,
                reasoning_effort: None,
            },
            placement,
            session: Some(HostedSession::Chat(native.clone())),
            console: Some(console.clone()),
            created_ms: 0,
            closed: false,
        };
        let pane = Pane {
            id: CardId::from_uuid(agent.id.as_uuid()),
            title: "Saved title".into(),
            user_title: Some("User title".into()),
            agent_title: None,
            pending_terminal_start: false,
            width_fraction: 0.6,
            kind: CardKind::Chat(native),
            scope: Some("/display/scope".into()),
        };
        let terminal = Pane {
            kind: CardKind::Terminal(console),
            ..pane.clone()
        };
        (agent, pane, terminal)
    }

    #[test]
    fn attention_managed_display_uses_exact_saved_native_or_console_membership_without_mutation() {
        let (agent, native, terminal) = fixture();
        let original = agent.clone();
        for pane in [native, terminal] {
            for scope in [
                Scope::Channel(ChannelId::new()),
                Scope::Worktree {
                    repository: "/legacy-display/.git".into(),
                    path: "/legacy-display/worktree".into(),
                },
            ] {
                let mut source = View::empty(agent.placement.clone());
                source.retired.push(pane.id);
                let target = View {
                    scope: scope.clone(),
                    revision: 8,
                    panes: vec![pane.clone()],
                    retired: vec![],
                    chat_pane_successions: Vec::new(),
                };
                let model = super::super::WorkspaceModel {
                    views: vec![source, target],
                    ..Default::default()
                };
                let display = managed_display(&model, &agent).unwrap();
                assert_eq!(display.scope, scope);
                assert_eq!(display.pane.as_ref(), Some(&pane));
                assert_eq!(
                    agent, original,
                    "display resolution cannot rewrite accepted execution ownership"
                );
            }
        }
    }

    #[test]
    fn attention_explicit_counterpart_activation_preserves_saved_surface_and_proof_fences() {
        let (agent, native, terminal) = fixture();
        let current_native = agent.session.clone().unwrap();
        let current_console = HostedSession::Terminal(agent.console.clone().unwrap());
        for pane in [native.clone(), terminal.clone()] {
            let scope = Scope::Channel(ChannelId::new());
            let mut model = super::super::WorkspaceModel {
                views: vec![View {
                    scope: scope.clone(),
                    revision: 1,
                    panes: vec![pane.clone()],
                    retired: vec![],
                    chat_pane_successions: Vec::new(),
                }],
                ..Default::default()
            };
            for requested in [&current_native, &current_console] {
                let display = ManagedDisplayIndex::new(&model)
                    .resolve_activation(&agent, requested)
                    .unwrap();
                assert_eq!(display.scope, scope);
                assert_eq!(
                    display.pane.as_ref(),
                    Some(&pane),
                    "a current counterpart cannot change the saved surface"
                );
            }
            let mut stale = current_native.clone();
            if let HostedSession::Chat(session) = &mut stale {
                session.proof.as_mut().unwrap().host_incarnation =
                    HostIncarnation::new("stale-owner");
            }
            assert!(
                ManagedDisplayIndex::new(&model)
                    .resolve_activation(&agent, &stale)
                    .is_none()
            );
            if let HostedSession::Chat(session) = &mut stale {
                session.proof = None;
            }
            assert!(
                ManagedDisplayIndex::new(&model)
                    .resolve_activation(&agent, &stale)
                    .is_none()
            );
            if let HostedSession::Chat(session) = &mut stale {
                session.proof = Some(HostSessionProof {
                    host_session_id: HostSessionId::new(""),
                    boot_id: BootId::new(""),
                    host_incarnation: HostIncarnation::new(""),
                });
            }
            assert!(
                ManagedDisplayIndex::new(&model)
                    .resolve_activation(&agent, &stale)
                    .is_none()
            );
            let mut unproved_agent = agent.clone();
            unproved_agent.session = Some(stale.clone());
            assert!(
                ManagedDisplayIndex::new(&model)
                    .resolve_activation(&unproved_agent, &stale)
                    .is_none(),
                "matching empty current and requested proofs cannot authorize the proved console pane"
            );
            if let HostedSession::Chat(session) = &mut stale {
                session.proof = None;
            }
            unproved_agent.session = Some(stale.clone());
            assert!(
                ManagedDisplayIndex::new(&model)
                    .resolve_activation(&unproved_agent, &stale)
                    .is_none(),
                "matching absent proofs are equality, not issued live ownership"
            );
            model.views.push(model.views[0].clone());
            assert!(
                ManagedDisplayIndex::new(&model)
                    .resolve_activation(&agent, &current_native)
                    .is_none()
            );
            model.views.truncate(1);
            model.views[0].panes.clear();
            model.views[0].retired.push(pane.id);
            assert!(
                ManagedDisplayIndex::new(&model)
                    .resolve_activation(&agent, &current_console)
                    .is_none()
            );
        }
        let empty = super::super::WorkspaceModel::default();
        let mut native_only = agent.clone();
        native_only.spec.surface = Surface::Terminal;
        native_only.console = None;
        let display = ManagedDisplayIndex::new(&empty)
            .resolve_activation(&native_only, &current_native)
            .unwrap();
        assert_eq!(display.scope, agent.placement);
        assert!(
            display.pane.is_none(),
            "unpublished activation uses exact current request, not historical spec.surface"
        );
        let mut alias = terminal;
        alias.id = CardId::new();
        let aliases = super::super::WorkspaceModel {
            views: vec![View {
                scope: Scope::Channel(ChannelId::new()),
                revision: 1,
                panes: vec![alias],
                retired: vec![],
                chat_pane_successions: Vec::new(),
            }],
            ..Default::default()
        };
        assert!(
            ManagedDisplayIndex::new(&aliases)
                .resolve_activation(&agent, &current_console)
                .is_none(),
            "an unpublished explicit counterpart cannot duplicate an existing inventory alias"
        );
    }

    #[test]
    fn attention_initial_activation_uses_proved_primary_and_preserves_saved_console() {
        let (mut agent, native, terminal) = fixture();
        agent.spec.surface = Surface::Terminal;
        let original = agent.clone();
        let model = super::super::WorkspaceModel::default();
        let id = agent.session.as_ref().unwrap().id();
        let resolved = ManagedDisplayIndex::new(&model)
            .activation_display(&agent, id)
            .unwrap();
        assert!(resolved.display.pane.is_none());
        assert_eq!(
            resolved.session,
            agent.session.clone().unwrap(),
            "typed primary beats historical surface preference and secondary console"
        );
        assert_eq!(agent, original);
        let saved = super::super::WorkspaceModel {
            views: vec![View {
                scope: agent.placement.clone(),
                revision: 1,
                panes: vec![terminal.clone()],
                retired: vec![],
                chat_pane_successions: Vec::new(),
            }],
            ..Default::default()
        };
        let resolved = ManagedDisplayIndex::new(&saved)
            .activation_display(&agent, id)
            .unwrap();
        assert_eq!(resolved.display.pane, Some(terminal.clone()));
        assert_eq!(
            resolved.session,
            HostedSession::Terminal(agent.console.clone().unwrap())
        );
        for incomplete_primary in [true, false] {
            let mut invalid = agent.clone();
            if incomplete_primary {
                if let Some(HostedSession::Chat(session)) = &mut invalid.session {
                    session.proof = None;
                }
            } else {
                let console = invalid.console.as_mut().unwrap();
                console.continuity = TerminalContinuity::RelaunchAvailable {
                    recipe: console.launch.clone(),
                    last_exit: None,
                };
            }
            assert!(
                ManagedDisplayIndex::new(&model)
                    .activation_display(&invalid, id)
                    .is_none()
            );
            assert!(
                ManagedDisplayIndex::new(&saved)
                    .activation_display(&invalid, id)
                    .is_none()
            );
        }
        let retired = super::super::WorkspaceModel {
            views: vec![View {
                scope: agent.placement.clone(),
                revision: 2,
                panes: vec![],
                retired: vec![native.id],
                chat_pane_successions: Vec::new(),
            }],
            ..Default::default()
        };
        assert!(
            ManagedDisplayIndex::new(&retired)
                .activation_display(&agent, id)
                .is_none()
        );
        let mut alias = native;
        alias.id = CardId::new();
        let aliases = super::super::WorkspaceModel {
            views: vec![View {
                scope: agent.placement.clone(),
                revision: 1,
                panes: vec![alias],
                retired: vec![],
                chat_pane_successions: Vec::new(),
            }],
            ..Default::default()
        };
        assert!(
            ManagedDisplayIndex::new(&aliases)
                .activation_display(&agent, id)
                .is_none()
        );
        let mut console_only = agent;
        console_only.session = None;
        assert_eq!(
            ManagedDisplayIndex::new(&model)
                .activation_display(&console_only, id)
                .unwrap()
                .session,
            HostedSession::Terminal(console_only.console.unwrap()),
            "only an actually absent primary permits the console-only legacy fallback"
        );
    }

    #[test]
    fn attention_initial_activation_defers_aliases_of_either_shared_uuid_surface() {
        let (agent, native, console) = fixture();
        let requested = agent.session.as_ref().unwrap().id();
        for (mut alias, canonical) in [
            (native.clone(), console.clone()),
            (console.clone(), native.clone()),
        ] {
            alias.id = CardId::new();
            let mut model = super::super::WorkspaceModel {
                views: vec![View {
                    scope: agent.placement.clone(),
                    revision: 1,
                    panes: vec![alias],
                    retired: vec![],
                    chat_pane_successions: Vec::new(),
                }],
                ..Default::default()
            };
            assert!(
                ManagedDisplayIndex::new(&model)
                    .activation_display(&agent, requested)
                    .is_none(),
                "an existing secondary alias cannot be treated as an unpublished actor"
            );
            model.views[0].panes.push(canonical.clone());
            assert_eq!(
                ManagedDisplayIndex::new(&model)
                    .activation_display(&agent, requested)
                    .unwrap()
                    .display
                    .pane,
                Some(canonical),
                "the exact canonical surface retains authority beside its counterpart alias"
            );
        }
    }

    #[test]
    fn attention_managed_aliases_defer_adoption_without_blocking_exact_shared_reconciliation() {
        let (agent, pane, _) = fixture();
        let mut alias = pane.clone();
        alias.id = CardId::new();
        let model = super::super::WorkspaceModel {
            views: vec![View {
                scope: Scope::Channel(ChannelId::new()),
                revision: 1,
                panes: vec![pane.clone(), alias],
                retired: vec![],
                chat_pane_successions: Vec::new(),
            }],
            ..Default::default()
        };
        let index = ManagedDisplayIndex::new(&model);
        assert!(
            index.resolve(&agent).is_none(),
            "an existing actor alias cannot produce another canonical adoption"
        );
        assert!(
            index.permits_projection(&agent, &pane),
            "existing shared alias migration must still be able to adopt the exact canonical descriptor"
        );
    }

    #[test]
    fn attention_managed_display_requires_complete_native_proof_even_when_both_descriptors_match() {
        let (mut agent, mut pane, _) = fixture();
        let crate::agent_execution::HostedSession::Chat(expected) = agent.session.as_mut().unwrap()
        else {
            unreachable!()
        };
        expected.proof = None;
        let CardKind::Chat(current) = &mut pane.kind else {
            unreachable!()
        };
        current.proof = None;
        let mut model = super::super::WorkspaceModel {
            views: vec![View {
                scope: Scope::Channel(ChannelId::new()),
                revision: 1,
                panes: vec![pane],
                retired: vec![],
                chat_pane_successions: Vec::new(),
            }],
            ..Default::default()
        };
        assert!(managed_display(&model, &agent).is_none());
        let mut proof = agent
            .console
            .as_ref()
            .unwrap()
            .continuity
            .live_proof()
            .unwrap();
        proof.host_incarnation = HostIncarnation::new("");
        let crate::agent_execution::HostedSession::Chat(expected) = agent.session.as_mut().unwrap()
        else {
            unreachable!()
        };
        expected.proof = Some(proof.clone());
        let CardKind::Chat(current) = &mut model.views[0].panes[0].kind else {
            unreachable!()
        };
        current.proof = Some(proof);
        assert!(managed_display(&model, &agent).is_none());
    }

    #[test]
    fn attention_archived_console_display_tolerates_only_its_observed_end_state() {
        let (mut agent, _, mut pane) = fixture();
        agent.closed = true;
        agent.origin = Origin::Automation {
            id: uuid::Uuid::new_v4(),
        };
        let CardKind::Terminal(console) = &mut pane.kind else {
            unreachable!()
        };
        let exit = TerminalExit {
            code: Some(0),
            signal: None,
            occurred_at_unix_ms: 1,
        };
        console.continuity = TerminalContinuity::Exited {
            last_exit: exit.clone(),
        };
        let mut model = super::super::WorkspaceModel {
            views: vec![View {
                scope: Scope::Channel(ChannelId::new()),
                revision: 1,
                panes: vec![pane.clone()],
                retired: vec![],
                chat_pane_successions: Vec::new(),
            }],
            ..Default::default()
        };
        assert!(managed_display(&model, &agent).is_some());
        let CardKind::Terminal(console) = &mut model.views[0].panes[0].kind else {
            unreachable!()
        };
        console.continuity = TerminalContinuity::RelaunchAvailable {
            recipe: console.launch.clone(),
            last_exit: Some(exit),
        };
        assert!(managed_display(&model, &agent).is_some());
        let CardKind::Terminal(console) = &mut model.views[0].panes[0].kind else {
            unreachable!()
        };
        console.continuity = TerminalContinuity::Live {
            host_session_id: HostSessionId::new("display-host"),
            boot_id: BootId::new("display-boot"),
            host_incarnation: HostIncarnation::new("replacement"),
        };
        assert!(
            managed_display(&model, &agent).is_none(),
            "archive display cannot accept a conflicting live owner"
        );
        let CardKind::Terminal(console) = &mut model.views[0].panes[0].kind else {
            unreachable!()
        };
        console.continuity = TerminalContinuity::Exited {
            last_exit: TerminalExit {
                code: Some(0),
                signal: None,
                occurred_at_unix_ms: 1,
            },
        };
        console.launch.working_directory = "/different".into();
        assert!(managed_display(&model, &agent).is_none());
        model.views[0].panes[0] = pane;
        agent.closed = false;
        assert!(
            managed_display(&model, &agent).is_none(),
            "live actor lookup always requires its exact live proof"
        );
    }

    #[test]
    fn a_finished_run_read_under_a_later_daemon_is_still_its_agents_pane() {
        use crate::{agent_execution::HostedSession, chat::NativeContinuity};
        let (mut agent, mut pane, _) = fixture();
        agent.origin = Origin::Automation {
            id: uuid::Uuid::new_v4(),
        };
        let retained = NativeContinuity::RetainedClaudeActor {
            protocol: NativeContinuity::RETAINED_ACTOR_PROTOCOL,
        };
        let Some(HostedSession::Chat(original)) = agent.session.as_mut() else {
            unreachable!()
        };
        original.native_continuity = retained.clone();
        let mut reader = original.clone();
        reader.native_continuity = NativeContinuity::ReconnectOnly;
        reader.proof.as_mut().unwrap().host_incarnation = HostIncarnation::new("later-daemon");
        let model = super::super::WorkspaceModel::default();
        let index = ManagedDisplayIndex::new(&model);
        let mut shows = |agent: &crate::agent_execution::Agent, session: &crate::chat::Session| {
            pane.kind = CardKind::Chat(session.clone());
            index.permits_projection(agent, &pane)
        };
        assert!(shows(&agent, &reader));

        // The daemon calls the agent of a run somebody opened theirs.
        let run = std::mem::replace(&mut agent.origin, Origin::User);
        assert!(shows(&agent, &reader));
        let mut theirs = reader.clone();
        theirs.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
        assert!(!shows(&agent, &theirs), "another conversation is not it");
        agent.origin = run;

        let mut live = reader.clone();
        live.native_continuity = retained;
        assert!(
            !shows(&agent, &live),
            "a later daemon's live conversation is not the run's reader"
        );
        let mut other = reader.clone();
        other.launch.recipe.working_directory = "/different".into();
        assert!(!shows(&agent, &other));
    }

    #[test]
    fn a_finished_codex_run_read_under_a_later_daemon_is_still_its_agents_pane() {
        use crate::{agent_execution::HostedSession, chat::NativeContinuity};
        let (mut agent, mut pane, _) = fixture();
        let runtime = tempfile::tempdir().unwrap();
        let Some(HostedSession::Chat(original)) = agent.session.as_mut() else {
            unreachable!()
        };
        original.launch.provider = crate::agent::Provider::Codex;
        original.launch.recipe.arguments = vec!["--remote".into(), "unix://".into()];
        original.native_continuity = NativeContinuity::ReconnectOnly;
        let thread = original.launch.session_id.take();
        let proof = original.proof.clone().unwrap();
        assert!(original.claim_owned_codex_listener(runtime.path(), &proof));
        original.launch.session_id = thread;
        assert!(original.owns_codex_listener());
        let mut reader = original.clone();
        reader.proof.as_mut().unwrap().host_incarnation = HostIncarnation::new("later-daemon");
        let model = super::super::WorkspaceModel::default();
        let index = ManagedDisplayIndex::new(&model);
        let mut shows = |session: &crate::chat::Session| {
            pane.kind = CardKind::Chat(session.clone());
            index.permits_projection(&agent, &pane)
        };
        assert!(shows(&reader));

        let mut theirs = reader.clone();
        theirs.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
        assert!(!shows(&theirs), "another conversation is not it");
        let mut served = reader.clone();
        served.owned_codex_listener = None;
        assert!(!shows(&served), "another server's thread is not it");
    }

    #[test]
    fn an_ended_managed_terminal_is_shown_whatever_it_reported_while_it_ran() {
        let (agent, _, mut pane) = fixture();
        let CardKind::Terminal(console) = &mut pane.kind else {
            unreachable!()
        };
        console.continuity = TerminalContinuity::RelaunchAvailable {
            recipe: console.launch.clone(),
            last_exit: Some(TerminalExit {
                code: Some(0),
                signal: None,
                occurred_at_unix_ms: 1,
            }),
        };
        // The last conversation its agent ran, which the agent's own record
        // of the terminal need not have.
        console.resume_hint = Some("claude --resume reported-later".into());
        console.transcript_path = Some("/transcripts/reported-later.log".into());
        let model = super::super::WorkspaceModel {
            views: vec![View {
                scope: Scope::Channel(ChannelId::new()),
                revision: 1,
                panes: vec![pane.clone()],
                retired: vec![],
                chat_pane_successions: Vec::new(),
            }],
            ..Default::default()
        };
        assert!(ManagedDisplayIndex::new(&model).permits_projection(&agent, &pane));

        let CardKind::Terminal(console) = &mut pane.kind else {
            unreachable!()
        };
        console.id = TerminalId::new();
        assert!(
            !ManagedDisplayIndex::new(&model).permits_projection(&agent, &pane),
            "another terminal is never the one the agent was issued"
        );
    }

    #[test]
    fn attention_managed_display_rejects_removed_replaced_ambiguous_and_unproven_canonical_panes() {
        let (agent, pane, _) = fixture();
        let scope = Scope::Channel(ChannelId::new());
        let mut model = super::super::WorkspaceModel {
            views: vec![View::empty(scope.clone())],
            ..Default::default()
        };
        assert_eq!(
            managed_display(&model, &agent).unwrap().scope,
            agent.placement
        );
        model.views[0].retired.push(pane.id);
        assert!(
            managed_display(&model, &agent).is_none(),
            "removal must not recreate the old target"
        );
        model.views[0].panes.push(pane.clone());
        assert!(
            managed_display(&model, &agent).is_some(),
            "one exact current owner beats its retired transfer source"
        );
        model.views.push(View {
            scope: Scope::Channel(ChannelId::new()),
            revision: 1,
            panes: vec![pane.clone()],
            retired: vec![],
            chat_pane_successions: Vec::new(),
        });
        assert!(managed_display(&model, &agent).is_none());
        model.views.pop();
        let CardKind::Chat(session) = &mut model.views[0].panes[0].kind else {
            unreachable!()
        };
        session.proof.as_mut().unwrap().host_incarnation = HostIncarnation::new("replacement");
        assert!(
            managed_display(&model, &agent).is_none(),
            "matching session ID never substitutes a replacement process"
        );
        let CardKind::Chat(session) = &mut model.views[0].panes[0].kind else {
            unreachable!()
        };
        session.proof = None;
        assert!(managed_display(&model, &agent).is_none());
        model.views[0].panes[0] = pane.clone();
        model.views[0].panes[0].id = CardId::new();
        model.views[0].retired.clear();
        assert!(
            managed_display(&model, &agent).is_none(),
            "legacy aliases must not manufacture a second canonical managed pane"
        );
    }
}

#[cfg(all(test, not(any(feature = "host", feature = "ui"))))]
mod draft_choice_merge_tests {
    use super::*;
    use crate::{agent::Provider, model::*};

    fn draft_pane() -> Pane {
        let id = TerminalId::new();
        Pane {
            id: CardId::new(),
            title: "Claude".into(),
            user_title: None,
            agent_title: None,
            pending_terminal_start: false,
            width_fraction: 1.,
            kind: CardKind::Chat(crate::chat::Session {
                id,
                launch: crate::chat::Launch {
                    provider: Provider::Claude,
                    recipe: LaunchRecipe {
                        program: "claude".into(),
                        arguments: vec![],
                        working_directory: "/repo".into(),
                        environment: Default::default(),
                        unset_environment: Default::default(),
                    },
                    session_id: None,
                    draft_model: None,
                },
                proof: None,
                terminal: None,
                owned_codex_listener: None,
                native_continuity: Default::default(),
            }),
            scope: None,
        }
    }

    fn session(pane: &mut Pane) -> &mut crate::chat::Session {
        let CardKind::Chat(session) = &mut pane.kind else {
            unreachable!()
        };
        session
    }

    fn chosen(pane: &Pane, model: &str) -> Pane {
        let mut pane = pane.clone();
        let session = session(&mut pane);
        session.launch.draft_model = Some(Box::new(ChatDraftModel {
            session: session.id,
            provider: session.launch.provider,
            model: Some(model.into()),
            reasoning: Some("low".into()),
        }));
        pane
    }

    fn permitted(pane: &Pane, mode: &str) -> Pane {
        let mut pane = pane.clone();
        session(&mut pane).launch.recipe.arguments = vec!["--permission-mode".into(), mode.into()];
        pane
    }

    /// Applies each window's update, built from the pane as `before` it, in
    /// order, the way the daemon admits them.
    fn admitted(before: &Pane, updates: &[&Pane]) -> Pane {
        let mut view = View {
            panes: vec![before.clone()],
            ..View::empty(Scope::Channel(ChannelId::new()))
        };
        for pane in updates {
            assert!(!view.source_update_conflicts(before, pane));
            view.apply(&Change::Update {
                before: before.clone(),
                pane: (*pane).clone(),
            })
            .unwrap();
        }
        view.panes.pop().unwrap()
    }

    #[test]
    fn a_launch_change_that_missed_a_draft_choice_keeps_it_in_either_order() {
        let draft = draft_pane();
        let choice = chosen(&draft, "haiku");
        let permission = permitted(&draft, "plan");
        let both = chosen(&permission, "haiku");
        assert_eq!(admitted(&draft, &[&choice, &permission]), both);
        assert_eq!(admitted(&draft, &[&permission, &choice]), both);
    }

    #[test]
    fn the_latest_of_two_draft_choices_wins() {
        let draft = draft_pane();
        let first = chosen(&draft, "haiku");
        let second = chosen(&draft, "opus");
        assert_eq!(admitted(&draft, &[&first, &second]), second);
        assert_eq!(admitted(&draft, &[&second, &first]), first);
    }

    #[test]
    fn two_launch_changes_from_one_draft_still_conflict() {
        let draft = draft_pane();
        let view = View {
            panes: vec![permitted(&draft, "plan")],
            ..View::empty(Scope::Channel(ChannelId::new()))
        };
        assert!(view.source_update_conflicts(&draft, &permitted(&draft, "acceptEdits")));
        // Restating a launch another window already saved is no conflict, nor
        // is a choice made over it.
        assert!(!view.source_update_conflicts(&draft, &permitted(&draft, "plan")));
        assert!(!view.source_update_conflicts(&draft, &chosen(&draft, "haiku")));
    }

    #[test]
    fn a_choice_that_reaches_a_started_or_replaced_draft_is_moot() {
        let draft = draft_pane();
        let mut started = draft.clone();
        session(&mut started).launch.session_id = Some("native".into());
        assert_eq!(
            admitted(&draft, &[&started, &chosen(&draft, "haiku")]),
            started
        );
        // A replacement built without the choice does not inherit it.
        let mut replaced = draft.clone();
        session(&mut replaced).id = TerminalId::new();
        assert_eq!(
            admitted(&draft, &[&chosen(&draft, "haiku"), &replaced]),
            replaced
        );
        // Nor does a choice turn a pane that is no longer a chat back into one.
        let mut browser = draft.clone();
        browser.kind = CardKind::Browser(BrowserSession {
            id: BrowserId::new(),
            current_url: "https://example.com".parse().unwrap(),
            history: vec![],
            history_index: 0,
            scroll_x: 0.,
            scroll_y: 0.,
            fidelity: BrowserRestoreFidelity::UrlOnly,
        });
        assert_eq!(
            admitted(&draft, &[&browser, &chosen(&draft, "haiku")]),
            browser
        );
    }

    #[test]
    fn a_choice_made_meanwhile_does_not_refuse_a_close() {
        let draft = draft_pane();
        assert!(same_removal_source(&draft, &chosen(&draft, "haiku")));
        assert!(!same_removal_source(&draft, &permitted(&draft, "plan")));
    }

    fn editor_pane(file: &str, reveal: Option<crate::model::LineReveal>) -> Pane {
        Pane {
            id: CardId::from_uuid(uuid::Uuid::from_u128(0xE001)),
            title: file.into(),
            user_title: None,
            agent_title: None,
            pending_terminal_start: false,
            width_fraction: 0.5,
            scope: None,
            kind: CardKind::Repository(RepositoryView {
                project: ProjectId::from_uuid(uuid::Uuid::nil()),
                repository: PathBuf::from("/repo"),
                worktree: PathBuf::from("/repo"),
                selected_file: Some(PathBuf::from(file)),
                reveal,
            }),
        }
    }

    fn line_reveal(line: u32, id: u128) -> crate::model::LineReveal {
        crate::model::LineReveal {
            line,
            request: uuid::Uuid::from_u128(id),
        }
    }

    #[test]
    fn stale_editor_reveal_never_reverts_file_or_overwrites_newer_reveal() {
        let r1 = line_reveal(10, 1);
        let r2 = line_reveal(25, 2);
        let a_none = editor_pane("a.rs", None);
        let a_r1 = editor_pane("a.rs", Some(r1));
        let a_r2 = editor_pane("a.rs", Some(r2));
        let b_none = editor_pane("b.rs", None);

        // Stale reveal on a.rs landing after the person switched to b.rs keeps b.rs.
        let mut view = View {
            panes: vec![b_none.clone()],
            ..View::empty(Scope::Channel(ChannelId::new()))
        };
        assert!(!view.source_update_conflicts(&a_none, &a_r1));
        assert!(
            !view
                .apply(&Change::Update {
                    before: a_none.clone(),
                    pane: a_r1.clone(),
                })
                .unwrap()
        );
        assert_eq!(view.panes[0], b_none);

        // Stale reveal R1 landing after R2 keeps R2.
        let mut view = View {
            panes: vec![a_r2.clone()],
            ..View::empty(Scope::Channel(ChannelId::new()))
        };
        assert!(
            !view
                .apply(&Change::Update {
                    before: a_none.clone(),
                    pane: a_r1.clone(),
                })
                .unwrap()
        );
        assert_eq!(view.panes[0], a_r2);

        // Stale reveal-clearing update on the same file keeps current reveal.
        let mut view = View {
            panes: vec![a_r1.clone()],
            ..View::empty(Scope::Channel(ChannelId::new()))
        };
        assert!(
            !view
                .apply(&Change::Update {
                    before: a_r1.clone(),
                    pane: a_none.clone(),
                })
                .unwrap()
        );
        assert_eq!(view.panes[0], a_r1);

        // Fresh reveal R2 based on R1 advances cleanly.
        assert!(
            view.apply(&Change::Update {
                before: a_r1,
                pane: a_r2.clone(),
            })
            .unwrap()
        );
        assert_eq!(view.panes[0], a_r2);
    }

    #[test]
    fn editor_file_switch_and_close_ignore_concurrent_reveal_but_preserve_target_reveal() {
        let r1 = line_reveal(12, 1);
        let a_none = editor_pane("a.rs", None);
        let a_r1 = editor_pane("a.rs", Some(r1));
        let b_none = editor_pane("b.rs", None);
        let b_r1 = editor_pane("b.rs", Some(r1));
        let c_none = editor_pane("c.rs", None);

        // Person switching a.rs -> b.rs does not conflict with a concurrent reveal on a.rs,
        // and clears the old file's reveal.
        let mut view = View {
            panes: vec![a_r1.clone()],
            ..View::empty(Scope::Channel(ChannelId::new()))
        };
        assert!(!view.source_update_conflicts(&a_none, &b_none));
        assert!(
            view.apply(&Change::Update {
                before: a_none.clone(),
                pane: b_none.clone(),
            })
            .unwrap()
        );
        assert_eq!(view.panes[0], b_none);

        // Switching a.rs (with r1) -> b.rs (carrying stale r1) also drops r1.
        let mut view = View {
            panes: vec![a_r1.clone()],
            ..View::empty(Scope::Channel(ChannelId::new()))
        };
        assert!(
            view.apply(&Change::Update {
                before: a_r1.clone(),
                pane: b_r1.clone(),
            })
            .unwrap()
        );
        assert_eq!(view.panes[0], b_none);

        // Converging on b.rs (with reveal: None) after b.rs already has r1 preserves r1.
        let mut view = View {
            panes: vec![b_r1.clone()],
            ..View::empty(Scope::Channel(ChannelId::new()))
        };
        assert!(!view.source_update_conflicts(&a_none, &b_none));
        assert!(
            !view
                .apply(&Change::Update {
                    before: a_none.clone(),
                    pane: b_none.clone(),
                })
                .unwrap()
        );
        assert_eq!(view.panes[0], b_r1);

        // Two different file switches (a.rs -> b.rs vs a.rs -> c.rs) still conflict.
        let view = View {
            panes: vec![b_none.clone()],
            ..View::empty(Scope::Channel(ChannelId::new()))
        };
        assert!(view.source_update_conflicts(&a_none, &c_none));

        // Presentation edit from a window that hasn't seen R1 preserves R1.
        let mut widened = a_none.clone();
        widened.width_fraction = 0.7;
        let mut view = View {
            panes: vec![a_r1.clone()],
            ..View::empty(Scope::Channel(ChannelId::new()))
        };
        assert!(!view.source_update_conflicts(&a_none, &widened));
        assert!(
            view.apply(&Change::Update {
                before: a_none.clone(),
                pane: widened,
            })
            .unwrap()
        );
        assert_eq!(view.panes[0].width_fraction, 0.7);
        assert_eq!(view.panes[0].kind, a_r1.kind);

        // Concurrent reveal does not refuse Close; switching files does.
        assert!(same_removal_source(&a_none, &a_r1));
        assert!(!same_removal_source(&a_none, &b_none));

        // Directory/repository panes (selected_file: None) match themselves and
        // never match a file pane.
        let mut dir_pane = a_none.clone();
        if let CardKind::Repository(view) = &mut dir_pane.kind {
            view.selected_file = None;
        }
        assert!(same_removal_source(&dir_pane, &dir_pane));
        assert!(!same_removal_source(&dir_pane, &a_none));

        // Validation refuses malformed reveals (missing selected_file or line 0).
        let mut invalid_dir = dir_pane;
        if let CardKind::Repository(view) = &mut invalid_dir.kind {
            view.reveal = Some(r1);
        }
        assert!(invalid_dir.validate().is_err());
        let mut invalid_line = a_none;
        if let CardKind::Repository(view) = &mut invalid_line.kind {
            view.reveal = Some(line_reveal(0, 99));
        }
        assert!(invalid_line.validate().is_err());
    }

    fn live_terminal_pane() -> Pane {
        Pane {
            id: CardId::new(),
            title: "Codex".into(),
            user_title: None,
            agent_title: None,
            pending_terminal_start: false,
            width_fraction: 0.5,
            scope: None,
            kind: CardKind::Terminal(TerminalSession {
                id: TerminalId::new(),
                launch: LaunchRecipe::shell(PathBuf::from("/repo")).unwrap(),
                continuity: TerminalContinuity::Live {
                    host_session_id: HostSessionId::new("host-1"),
                    boot_id: BootId::new("boot-1"),
                    host_incarnation: HostIncarnation::new("inc-1"),
                },
                transcript_path: None,
                resume_hint: None,
                owned_codex_listener: None,
                recovery_origin: None,
                predecessor: None,
            }),
        }
    }

    fn terminal_worker_basis() -> TerminalRemovalBasis {
        TerminalRemovalBasis::Worker {
            owner: HostSessionProof {
                host_session_id: HostSessionId::new("host-1"),
                boot_id: BootId::new("boot-1"),
                host_incarnation: HostIncarnation::new("inc-1"),
            },
            instance: uuid::Uuid::new_v4(),
        }
    }

    #[test]
    fn terminal_self_reports_preserve_removal_source_but_identity_changes_do_not() {
        let before = live_terminal_pane();
        let mut reported = before.clone();
        if let CardKind::Terminal(session) = &mut reported.kind {
            session.resume_hint = Some("codex resume session-1".into());
            session.transcript_path = Some(PathBuf::from("/tmp/transcript.log"));
        }
        assert!(same_removal_source(&before, &reported));

        let mut relaunched = before.clone();
        if let CardKind::Terminal(session) = &mut relaunched.kind {
            session.launch.arguments.push("--other".into());
        }
        assert!(!same_removal_source(&before, &relaunched));

        let mut replacement = before.clone();
        if let CardKind::Terminal(session) = &mut replacement.kind {
            session.continuity = TerminalContinuity::Live {
                host_session_id: HostSessionId::new("host-2"),
                boot_id: BootId::new("boot-1"),
                host_incarnation: HostIncarnation::new("inc-1"),
            };
        }
        assert!(!same_removal_source(&before, &replacement));
    }

    #[test]
    fn terminal_source_updates_merge_disjoint_runtime_fields_and_refuse_conflicts() {
        let before = live_terminal_pane();
        let mut with_hint_and_transcript = before.clone();
        if let CardKind::Terminal(session) = &mut with_hint_and_transcript.kind {
            session.resume_hint = Some("codex resume live-1".into());
            session.transcript_path = Some(PathBuf::from("/tmp/t1.log"));
        }
        let mut ended = before.clone();
        if let CardKind::Terminal(session) = &mut ended.kind {
            session.continuity = TerminalContinuity::Exited {
                last_exit: TerminalExit {
                    code: Some(0),
                    signal: None,
                    occurred_at_unix_ms: 42,
                },
            };
        }
        let worker = terminal_worker_basis();
        let end_change = Change::UpdateTerminalSource {
            before: before.clone(),
            pane: ended.clone(),
            worker: worker.clone(),
        };
        let mut view = View {
            panes: vec![with_hint_and_transcript.clone()],
            ..View::empty(Scope::Channel(ChannelId::new()))
        };
        // Window reporting Exited does not conflict with daemon's concurrent
        // resume_hint / transcript_path updates and preserves both.
        assert!(!view.change_source_conflicts(&end_change));
        assert!(view.apply(&end_change).unwrap());
        let CardKind::Terminal(merged) = &view.panes[0].kind else {
            unreachable!()
        };
        assert_eq!(merged.resume_hint.as_deref(), Some("codex resume live-1"));
        assert_eq!(
            merged.transcript_path.as_deref(),
            Some(std::path::Path::new("/tmp/t1.log"))
        );
        assert!(matches!(
            merged.continuity,
            TerminalContinuity::Exited { .. }
        ));

        // Reverse order: daemon reporting a newer hint after Exited keeps Exited.
        let mut hint_only = before.clone();
        if let CardKind::Terminal(session) = &mut hint_only.kind {
            session.resume_hint = Some("codex resume live-2".into());
        }
        let hint_change = Change::UpdateTerminalSource {
            before: before.clone(),
            pane: hint_only,
            worker: worker.clone(),
        };
        let mut ended_view = View {
            panes: vec![ended.clone()],
            ..View::empty(Scope::Channel(ChannelId::new()))
        };
        assert!(!ended_view.change_source_conflicts(&hint_change));
        assert!(ended_view.apply(&hint_change).unwrap());
        let CardKind::Terminal(merged) = &ended_view.panes[0].kind else {
            unreachable!()
        };
        assert_eq!(merged.resume_hint.as_deref(), Some("codex resume live-2"));
        assert!(matches!(
            merged.continuity,
            TerminalContinuity::Exited { .. }
        ));

        // Two distinct concurrent resume_hint writes conflict so stale hints cannot win.
        let mut stale_hint = before.clone();
        if let CardKind::Terminal(session) = &mut stale_hint.kind {
            session.resume_hint = Some("codex resume stale".into());
        }
        let stale_change = Change::UpdateTerminalSource {
            before: before.clone(),
            pane: stale_hint,
            worker: worker.clone(),
        };
        let current_view = View {
            panes: vec![with_hint_and_transcript],
            ..View::empty(Scope::Channel(ChannelId::new()))
        };
        assert!(current_view.change_source_conflicts(&stale_change));

        // A replacement live proof conflicts even for a hint-only update.
        let mut replacement = before.clone();
        if let CardKind::Terminal(session) = &mut replacement.kind {
            session.continuity = TerminalContinuity::Live {
                host_session_id: HostSessionId::new("host-2"),
                boot_id: BootId::new("boot-1"),
                host_incarnation: HostIncarnation::new("inc-1"),
            };
        }
        let replaced_view = View {
            panes: vec![replacement],
            ..View::empty(Scope::Channel(ChannelId::new()))
        };
        assert!(replaced_view.change_source_conflicts(&hint_change));

        // Uncontested transitions that gain or replace live_proof (e.g. cold
        // recovery or daemon-upgrade adoption) and idempotent echoes succeed,
        // while a diverged current still conflicts.
        let mut relaunch = before.clone();
        if let CardKind::Terminal(session) = &mut relaunch.kind {
            session.continuity = TerminalContinuity::RelaunchAvailable {
                recipe: session.launch.clone(),
                last_exit: None,
            };
        }
        let adopt_change = Change::UpdateTerminalSource {
            before: relaunch.clone(),
            pane: before.clone(),
            worker: worker.clone(),
        };
        let uncontested = View {
            panes: vec![relaunch.clone()],
            ..View::empty(Scope::Channel(ChannelId::new()))
        };
        assert!(!uncontested.change_source_conflicts(&adopt_change));
        let echoed = View {
            panes: vec![before.clone()],
            ..View::empty(Scope::Channel(ChannelId::new()))
        };
        assert!(!echoed.change_source_conflicts(&adopt_change));
        let mut diverged = relaunch;
        if let CardKind::Terminal(session) = &mut diverged.kind {
            session.resume_hint = Some("codex resume diverged".into());
        }
        let diverged_view = View {
            panes: vec![diverged],
            ..View::empty(Scope::Channel(ChannelId::new()))
        };
        assert!(diverged_view.change_source_conflicts(&adopt_change));

        let mut next_inc = before.clone();
        if let CardKind::Terminal(session) = &mut next_inc.kind {
            session.continuity = TerminalContinuity::Live {
                host_session_id: HostSessionId::new("host-2"),
                boot_id: BootId::new("boot-1"),
                host_incarnation: HostIncarnation::new("inc-2"),
            };
        }
        let upgrade_change = Change::UpdateTerminalSource {
            before: before.clone(),
            pane: next_inc.clone(),
            worker,
        };
        let before_upgrade_view = View {
            panes: vec![before],
            ..View::empty(Scope::Channel(ChannelId::new()))
        };
        assert!(!before_upgrade_view.change_source_conflicts(&upgrade_change));
        let after_upgrade_view = View {
            panes: vec![next_inc],
            ..View::empty(Scope::Channel(ChannelId::new()))
        };
        assert!(!after_upgrade_view.change_source_conflicts(&upgrade_change));
    }
}
