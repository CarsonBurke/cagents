//! A client projection of daemon-owned scope views. Pending local intentions
//! are layered over snapshots until acknowledged; snapshots never erase them.
mod discovery;
mod lifecycle;
mod projection_view_facts;
mod reconcile;
pub(super) mod seed_refusal;
mod settled_publication;
mod settlement;
mod strip_move;
mod sync;
mod view_index;

use super::reconciliation_timing::{Pass, Stage, measure};
use super::*;
use crate::model::ChannelId;
use crate::revision::Revisioned;
use crate::workspace_model::{
    ModelEdit,
    views::{self, Change, Pane, PendingPaneClose, Scope, View},
};
mod removal;
pub(super) use strip_move::StripMove;
/// What became of a pane closed before its views answered, once they have.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DeferredCapture {
    /// Not decided yet: an edit to it is still on its way, or the registry
    /// shows it somewhere this window can't yet read.
    Wait,
    /// No view shows it: it was this window's own.
    Unlisted,
    /// A view shows it as it closed: its removal is captured.
    Captured,
    /// A view shows it holding something else now, which stays there.
    Changed,
}

/// Where the registry stands on a pane this window holds, once the views
/// have answered.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum RemovalStanding {
    /// Not decided yet: an edit or creation of it is still on its way, or
    /// it can't be read as one pane yet.
    Wait,
    /// No view shows it: it is this window's own.
    Unlisted,
    /// A view shows it holding something else now, as another window's
    /// edit leaves it, or more than one view shows it.
    Changed,
    /// A view shows it as this window holds it.
    Listed(Scope, Box<Pane>),
}

pub(super) use crate::workspace_model::removal::{
    TerminalCleanupAuthority, TerminalRemovalReceipt,
};

/// One immutable projection for a publication pass. Scope discovery includes
/// historical directories, but their cards never become open shared panes.
struct LocalViews {
    scopes: Vec<Scope>,
    cards: HashMap<Scope, Vec<CardId>>,
    panes: HashMap<Scope, Vec<Pane>>,
    /// Seeded scopes whose panes equal their baseline, so `panes` leaves them
    /// out: publishing one changes nothing unless a transfer reaches it. Only
    /// a complete save's projection settles any.
    settled: HashSet<Scope>,
}

/// One pane of a scope as this window would publish it, borrowed from its
/// card and what is layered over it, so a pane that matches its baseline is
/// never copied.
enum LocalPane<'a> {
    /// A pane held as its view lists it while its saved descriptor settles.
    Held(&'a Pane),
    Card {
        card: &'a CardState,
        kind: &'a CardKind,
        title: &'a str,
        width_fraction: f32,
        user_title: Option<&'a String>,
        /// The registry's, echoed so publishing the pane never changes it.
        agent_title: Option<&'a String>,
        pending_terminal_start: bool,
        scope: Option<&'a Path>,
    },
}

impl<'p> LocalPane<'p> {
    fn to_pane(&self) -> Pane {
        match *self {
            Self::Held(pane) => pane.clone(),
            Self::Card {
                card,
                kind,
                title,
                width_fraction,
                user_title,
                agent_title,
                pending_terminal_start,
                scope,
            } => Pane {
                id: card.id,
                title: title.to_owned(),
                user_title: user_title.cloned(),
                agent_title: agent_title.cloned(),
                pending_terminal_start,
                width_fraction,
                kind: views::shared_kind(kind),
                scope: scope.map(Path::to_owned),
            },
        }
    }

    /// Whether `local` would publish exactly `shared`, in order.
    fn all_match(mut local: impl Iterator<Item = LocalPane<'p>>, shared: &[Pane]) -> bool {
        let mut shared = shared.iter();
        loop {
            match (local.next(), shared.next()) {
                (None, None) => return true,
                (Some(local), Some(shared)) if local.matches(shared) => {}
                _ => return false,
            }
        }
    }

    /// Whether [`Self::to_pane`] would equal `pane`, but for an agent's
    /// name: the window only echoes the registry's, which it learns only
    /// once the registry projects, so a window starting with its saved
    /// panes matches the registry's whatever names agents gave them.
    fn matches(&self, pane: &Pane) -> bool {
        match *self {
            Self::Held(held) => held == pane,
            Self::Card {
                card,
                kind,
                title,
                width_fraction,
                user_title,
                agent_title: _,
                pending_terminal_start,
                scope,
            } => {
                let Pane {
                    id: shared_id,
                    title: shared_title,
                    user_title: shared_user_title,
                    agent_title: _,
                    pending_terminal_start: shared_pending,
                    width_fraction: shared_width,
                    kind: shared_kind,
                    scope: shared_scope,
                } = pane;
                *shared_id == card.id
                    && shared_title == title
                    && shared_user_title.as_ref() == user_title
                    && *shared_pending == pending_terminal_start
                    && *shared_width == width_fraction
                    && shared_scope.as_deref() == scope
                    && views::is_shared_kind(kind, shared_kind)
            }
        }
    }

    /// Like [`Self::matches`], but ignores a one-shot editor `reveal` when
    /// admitting a window's saved panes against an existing registry view.
    fn matches_for_admission(&self, pane: &Pane) -> bool {
        if self.matches(pane) {
            return true;
        }
        let Self::Card {
            card,
            kind,
            title,
            width_fraction,
            user_title,
            agent_title: _,
            pending_terminal_start,
            scope,
        } = *self
        else {
            return false;
        };
        let Pane {
            id: shared_id,
            title: shared_title,
            user_title: shared_user_title,
            agent_title: _,
            pending_terminal_start: shared_pending,
            width_fraction: shared_width,
            kind: shared_kind,
            scope: shared_scope,
        } = pane;
        *shared_id == card.id
            && shared_title == title
            && shared_user_title.as_ref() == user_title
            && *shared_pending == pending_terminal_start
            && *shared_width == width_fraction
            && shared_scope.as_deref() == scope
            && matches!(
                shared_kind,
                CardKind::Repository(shared)
                    if shared.project == crate::model::ProjectId::from_uuid(uuid::Uuid::nil())
            )
            && views::same_editor_file(kind, shared_kind)
    }
}

/// Whether a new chat's first message may start its provider.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FirstSendAdmission {
    /// The registry lists the pane, or will before the start reaches it.
    Admitted,
    /// The pane's scope is still loading or held back; the message waits.
    Waiting,
    /// The scope's saved checkout or view was refused.
    Refused,
}

/// Why a saved channel's checkout was not shared.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CheckoutRefusal {
    /// Something at the saved path is not one of the project's worktrees.
    Occupied,
    /// The checkout couldn't be confirmed, here or by the daemon, for
    /// `error`, the most precise reason known. `present` when something
    /// is at the saved path, which then wasn't removed, and `registered` when
    /// Git still records it as a worktree of the project.
    Failed {
        error: String,
        present: bool,
        registered: bool,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SavedCheckoutWait {
    Project,
    Publication { attempt: uuid::Uuid, retry: bool },
}

/// What holds a scope back until a pane here gives way to its shared one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum ScopeBlocker {
    /// `alias`, a pane of the window's own, which can't give way to the
    /// `shared` one yet. `taken` is whether another alias's draft was already
    /// going there. [`Cagents::pane_holding`] says what still holds them.
    Pane {
        alias: CardId,
        shared: CardId,
        taken: bool,
    },
    /// The view that lists the shared pane, which can't show here yet.
    View(Scope),
}

/// What a pane here still has that keeps one pane from replacing another.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum PaneHold {
    /// Its chat was closed in another window and is kept here until its
    /// reader closes it, whatever is left in it.
    Closed,
    /// Something its reader finishes or discards: a draft, a message that
    /// may not have arrived, an answer half given, an open file chooser.
    Unfinished,
    /// Its conversation stays connected behind the terminal shown for it.
    Parked,
    /// Work that ends without its reader.
    UnderWay,
}

/// Which scopes need local presentation projected. A selected pass still
/// consults the complete canonical ownership set; it never treats a partial
/// pane map as proof that a resource is unowned.
#[derive(Clone, Copy)]
enum ViewProjection<'a> {
    All,
    /// A repository load follows the complete affected ownership closure while
    /// retaining structural admission, alias, notification and save semantics.
    Structural(&'a HashSet<Scope>),
    /// Proven presentation-only changes may defer local replica capture.
    Selected(&'a [Scope]),
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum ProjectionResource {
    Terminal(TerminalId),
    Chat(TerminalId),
    Browser(crate::model::BrowserId),
}

fn projection_resource(kind: &CardKind) -> Option<ProjectionResource> {
    match kind {
        CardKind::Terminal(session) => Some(ProjectionResource::Terminal(session.id)),
        CardKind::Chat(session) => Some(ProjectionResource::Chat(session.id)),
        CardKind::Browser(session) => Some(ProjectionResource::Browser(session.id)),
        _ => None,
    }
}

/// Each open card's worktree during one projection, and the cards each path
/// holds, so a view's cards are known without a scan.
#[derive(Default)]
struct CardWorktrees {
    paths: HashMap<CardId, PathBuf>,
    cards: HashMap<PathBuf, HashSet<CardId>>,
    /// During a warm projection, changes when a path gains its first card or loses its last.
    occupancy_revision: Option<usize>,
}

impl CardWorktrees {
    fn new(track_occupancy: bool) -> Self {
        Self {
            occupancy_revision: track_occupancy.then_some(0),
            ..Self::default()
        }
    }

    fn holds(&self, path: &Path) -> bool {
        self.cards.contains_key(path)
    }

    /// The cards resolving to `path`, in no particular order.
    fn cards_in(&self, path: &Path) -> impl Iterator<Item = CardId> + '_ {
        self.cards.get(path).into_iter().flatten().copied()
    }

    fn insert(&mut self, card: CardId, path: &Path) {
        if self.occupancy_revision.is_some()
            && self.paths.get(&card).is_some_and(|held| held == path)
        {
            return;
        }
        self.remove(card);
        let path = path.to_owned();
        let occupied = self.cards.len();
        self.cards.entry(path.clone()).or_default().insert(card);
        if let Some(revision) = &mut self.occupancy_revision {
            *revision += usize::from(self.cards.len() != occupied);
        }
        self.paths.insert(card, path);
    }

    fn remove(&mut self, card: CardId) {
        let Some(path) = self.paths.remove(&card) else {
            return;
        };
        if let Some(cards) = self.cards.get_mut(&path) {
            cards.remove(&card);
            if cards.is_empty() {
                self.cards.remove(&path);
                if let Some(revision) = &mut self.occupancy_revision {
                    *revision += 1;
                }
            }
        }
    }
}

/// Root resolution and repository authority stay fixed during one synchronous
/// reconciliation; card membership and descriptors are projected afresh.
struct ViewScopeTopology<'a> {
    roots: worktree_ui::WorktreeRoots<'a>,
    authorities: ViewScopeAuthorities<'a>,
}

enum ViewScopeAuthorities<'a> {
    Borrowed {
        repositories: HashMap<&'a Path, &'a Path>,
        projects: HashSet<&'a Path>,
    },
    /// The topology discovery keeps between passes.
    Kept {
        repositories: &'a HashMap<PathBuf, PathBuf>,
        projects: &'a HashSet<PathBuf>,
    },
}

/// Whether `card` is an open terminal whose process has ended.
fn open_ended_terminal(card: &CardState) -> bool {
    card.existence.is_open()
        && matches!(&card.kind, CardKind::Terminal(session) if terminal_ended(session))
}

/// Whether `card` is a pane of the worktree view it resolves to: an open
/// card that is not a utility page.
fn shows_in_worktree(card: &CardState) -> bool {
    card.existence.is_open() && !card.kind.is_utility()
}

impl ViewScopeAuthorities<'_> {
    fn repository_for(&self, path: &Path) -> Option<&Path> {
        match self {
            Self::Borrowed { repositories, .. } => repositories.get(path).copied(),
            Self::Kept { repositories, .. } => repositories.get(path).map(PathBuf::as_path),
        }
    }

    fn contains_repository(&self, repository: &Path) -> bool {
        match self {
            Self::Borrowed { projects, .. } => projects.contains(repository),
            Self::Kept { projects, .. } => projects.contains(repository),
        }
    }
}

struct ScopeDiscovery<'a> {
    scopes: Vec<Cow<'a, Scope>>,
    cards: ScopeCards<'a>,
}

struct ScopeCards<'a> {
    worktree_cards: Vec<(&'a CardState, &'a Path)>,
    /// Every card a channel lists, by its identity, which is unique in a
    /// workspace.
    channeled: HashMap<CardId, &'a CardState>,
}

struct ScopeMembers<'a> {
    worktrees: HashMap<&'a Path, Vec<&'a CardState>>,
    channels: HashMap<crate::model::ChannelId, Vec<&'a CardState>>,
}

impl<'a> ScopeMembers<'a> {
    fn get(&self, scope: &Scope) -> Option<&[&'a CardState]> {
        match scope {
            Scope::Channel(id) => self.channels.get(id).map(Vec::as_slice),
            Scope::Worktree { path, .. } => self.worktrees.get(path.as_path()).map(Vec::as_slice),
        }
    }
}

/// Preserve durable-card order within each logical resource. Canonical and
/// pending ownership use separate indexes because their alias sets differ.
fn unowned_aliases<'a>(
    cards: impl Iterator<Item = &'a CardState>,
    owned: &HashSet<CardId>,
) -> HashMap<ProjectionResource, Vec<&'a CardState>> {
    let mut aliases = HashMap::<_, Vec<_>>::new();
    for card in cards.filter(|card| card.existence.is_open() && !owned.contains(&card.id)) {
        if let Some(resource) = projection_resource(&card.kind) {
            aliases.entry(resource).or_default().push(card);
        }
    }
    aliases
}

/// A user title or width edit may follow a pane moved by another window.
pub(super) fn peer_transfer_presentation(change: &Change) -> Option<CardId> {
    let Change::Update { before, pane } = change else {
        return None;
    };
    (before.kind == pane.kind
        && !views::updates_source(before, pane)
        && (before.user_title != pane.user_title || before.width_fraction != pane.width_fraction))
        .then_some(pane.id)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PeerPresentation {
    /// A first-write receipt proved the former owner never applied the edit.
    Unapplied,
    /// A conditional presentation retry was queued for the new owner.
    Retargeted,
}

/// Carry only the editable fields whose original value still matches the pane.
pub(super) fn moved_presentation(before: &Pane, wanted: &Pane, current: &Pane) -> Pane {
    let mut pane = current.clone();
    if before.user_title != wanted.user_title && before.user_title == current.user_title {
        pane.user_title.clone_from(&wanted.user_title);
        pane.title.clone_from(&wanted.title);
    }
    if before.width_fraction != wanted.width_fraction
        && before.width_fraction == current.width_fraction
    {
        pane.width_fraction = wanted.width_fraction;
    }
    pane
}

/// Whole descriptors can contain concurrently changed metadata even for the
/// same process. Retry only while the complete base is still authoritative;
/// the daemon must also enforce this fence when it applies the operation.
fn can_retry_source_fields(before: &Pane, current: &Pane) -> bool {
    views::same_source_kind(&before.kind, &current.kind)
        && before.pending_terminal_start == current.pending_terminal_start
        && before.scope == current.scope
        && match &before.kind {
            CardKind::Terminal(session) => session
                .continuity
                .live_proof()
                .is_some_and(|proof| proof.is_complete()),
            CardKind::Chat(session) => session
                .proof
                .as_ref()
                .is_some_and(crate::model::HostSessionProof::is_complete),
            CardKind::Browser(_) | CardKind::Repository(_) | CardKind::PullRequests(_) => true,
            _ => false,
        }
}

/// A Close that could not take effect, said once the pane is shown again.
pub(in crate::app) fn pane_kept(pane: Option<&str>) -> String {
    let subject = pane.unwrap_or("This pane");
    format!("{subject} couldn't be removed right now, so it was kept. Close it again.")
}

/// A Close the registry kept the pane through, where this window has nothing
/// to show it in now, such as a worktree with no other open pane.
pub(super) fn pane_kept_elsewhere(pane: Option<&str>) -> String {
    let subject = pane.unwrap_or("This pane");
    format!(
        "{subject} couldn't be removed everywhere, so it may come back. Close it again if it does."
    )
}

/// A Close the registry refused or never received. The pane stays closed
/// here, under its identity, but other windows may still show it. The notice
/// comes once the pane is gone, so it names the pane when it has a title.
pub(super) fn pane_closed_here_kept_elsewhere(title: Option<&str>) -> String {
    match title {
        Some(title) => format!(
            "The pane \u{201c}{title}\u{201d} closed here, but other windows may still show it. Close it there if they do."
        ),
        None => {
            "This pane closed here, but other windows may still show it. Close it there if they do."
                .to_owned()
        }
    }
}

/// Any other pane edit the registry would not save: a rename, a resize, a
/// move or an added pane. This window then shows the panes as saved.
pub(super) const PANE_CHANGE_NOT_SAVED: &str = "A pane change couldn't be saved. Try it again.";

/// A pane's conversation or terminal changed elsewhere, as when another
/// window or its agent updated it, while this window was saving its own
/// change to it. The pane now shows that version.
pub(super) const PANE_CHANGED_ELSEWHERE: &str =
    "This pane changed elsewhere at the same time, so it now shows that version.";

/// [`PANE_CHANGED_ELSEWHERE`] once this window's rename or resize of the
/// pane has been saved again on top of that version.
pub(super) const PANE_CHANGED_ELSEWHERE_KEPT_LAYOUT: &str = "This pane changed elsewhere at the same time, so it now shows that version, with this window's name and width.";

/// What a fenced pane tells its reader, whatever its kind.
pub(super) const FENCED_PANE_EXPLANATION: &str = "cagents can't confirm that this pane's saved session is the one its agent is running now, so the pane stays as saved and won't reconnect. Other panes here work normally. Closing the pane doesn't stop its agent.";

/// Canonical managed panes whose saved descriptor no longer matches the
/// registry's actor, or whose card is ambiguous. Each one stays inert alone:
/// it neither projects nor publishes, while its scope's other panes proceed.
pub(super) fn quarantined_managed_panes(
    model: &crate::workspace_model::WorkspaceModel,
    views: &[View],
    display_index: &views::ManagedDisplayIndex<'_>,
) -> HashSet<CardId> {
    let managed = model
        .agents
        .iter()
        .map(|agent| (CardId::from_uuid(agent.id.as_uuid()), agent))
        .collect::<HashMap<_, _>>();
    views
        .iter()
        .flat_map(|view| &view.panes)
        .filter(|pane| {
            managed
                .get(&pane.id)
                .is_some_and(|agent| !display_index.permits_projection(agent, pane))
        })
        .map(|pane| pane.id)
        .collect()
}

/// Why one of `scopes` is not admitted by the registry yet, with the held scope.
fn view_scope_hold_detail<'a>(
    state: &State,
    mut scopes: impl Iterator<Item = &'a Scope>,
) -> Option<(&'a Scope, &'static str)> {
    scopes.find_map(|scope| {
        if state.refused_saved_checkouts.contains_key(scope) {
            Some((scope, "its saved checkout could not be verified"))
        } else if state.seeding.contains(scope) {
            Some((scope, "its panes are still being restored"))
        } else if state.seed_failures.contains_key(scope) {
            Some((scope, "the background service refused its saved panes"))
        } else if state.blocked.contains(scope) {
            Some((
                scope,
                "its view holds a managed agent this window may not show yet",
            ))
        } else if !state.initialized.contains(scope) {
            Some((
                scope,
                "the background service has not accepted its panes yet",
            ))
        } else {
            None
        }
    })
}

/// Why one of `scopes` is not admitted by the registry yet.
fn view_scope_hold<'a>(
    state: &State,
    scopes: impl Iterator<Item = &'a Scope>,
) -> Option<&'static str> {
    view_scope_hold_detail(state, scopes).map(|(_, reason)| reason)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum WorkspaceReopening {
    Observed(HostSessionProof),
    Unverified,
}

impl WorkspaceReopening {
    pub(super) fn proof(&self) -> Option<&HostSessionProof> {
        match self {
            Self::Observed(proof) => Some(proof),
            Self::Unverified => None,
        }
    }
}

/// A pane going back to the project it works in, waiting for the channel
/// made for it there.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct AwaitedMove {
    pub(super) card: CardId,
    pub(super) channel: crate::model::ChannelId,
    /// Where the pane was shown when the person chose to move it back. Moved
    /// anywhere else since, it stays where they put it.
    pub(super) from: Scope,
    published: Option<crate::workspace_model::ChannelIncarnation>,
}

/// Where a pane moves from.
pub(super) struct PaneSource<'a> {
    pub(super) scope: Cow<'a, Scope>,
    /// The revision of the view that lists it. None lists a terminal only
    /// this window shows, which moving shares.
    pub(super) revision: Option<u64>,
    /// The project it is shown in.
    pub(super) shown_in: &'a Path,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::app) struct RequestedTransfer {
    pub(in crate::app) card: CardId,
    pub(in crate::app) created_channel: Option<crate::workspace_model::ChannelIncarnation>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct DeferredDefaultPane {
    pub(super) scope: Scope,
    pub(super) directory: PathBuf,
    pub(super) intent: TerminalStartIntent,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct TerminalRetirement {
    pub(super) terminal: TerminalId,
    pub(super) sequence: u64,
}

#[derive(Clone)]
struct RetainedEditorChange {
    source: RetainedEditorChangeSource,
    blocker: RetainedEditorBlocker,
}

#[derive(Clone)]
enum RetainedEditorChangeSource {
    Replacement(Box<(CardKind, CardKind)>),
    Removal { retired: bool },
}

/// What an editor has to finish before it can be put away.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RetainedEditorBlocker {
    Saving,
    Recovery,
    Durability,
    UnsavedEdits,
    PendingWork,
}

impl RetainedEditorBlocker {
    fn guidance(self) -> &'static str {
        match self {
            Self::Saving => "Wait for the editor's save to finish.",
            Self::Recovery => "Choose Retry file recovery in this window.",
            Self::Durability => "Choose Retry save or Reload in the editor first.",
            Self::UnsavedEdits => "Save or discard its unsaved edits here first.",
            Self::PendingWork => "Finish the editor's pending work here first.",
        }
    }
}

/// An unseen line reveal request waiting until its editor runtime is attached
/// for the same file, so re-attaching or unparking never loses the request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct PendingReveal {
    pub(super) repository: PathBuf,
    pub(super) worktree: PathBuf,
    pub(super) selected_file: PathBuf,
    pub(super) reveal: crate::model::LineReveal,
}

impl PendingReveal {
    pub(super) fn matches(&self, view: &crate::model::RepositoryView) -> bool {
        view.repository == self.repository
            && view.worktree == self.worktree
            && view.selected_file.as_deref() == Some(self.selected_file.as_path())
    }
}

#[derive(Default)]
pub(super) struct State {
    pub(super) automation_interaction: super::automation_pane::State,
    /// Panes going back to the project they work in, each waiting for the
    /// channel made for it there to be published (#6630).
    pub(super) moves_awaiting_channel: Vec<AwaitedMove>,
    pub(super) removals: HashMap<CardId, Option<removal::RemovalSource>>,
    // Full snapshots advance view/agent authority. Metadata-only folds advance
    // the outer model sequence without supplying either of these collections.
    pub(super) snapshot_sequence: u64,
    /// The worktree topology revision the last complete reconciliation read.
    pub(super) reconciled_topology: u64,
    pub(super) terminal_source_workers: HashMap<
        CardId,
        (
            TerminalId,
            crate::workspace_model::views::TerminalRemovalBasis,
        ),
    >,
    pub(super) scope_absences: HashMap<Scope, u64>,
    pub(super) view_sequences: HashMap<Scope, u64>,
    pub(super) metadata_revisions: HashMap<super::workspace_model_sync::MetadataKey, u64>,
    pub(super) automation_agent_floor: u64,
    /// Retain an exact source only while a withdrawn pane still projects here.
    withdrawn_automation_agents: HashMap<CardId, crate::agent_execution::Agent>,
    /// The conversation each hidden run's chat last showed here, which storage
    /// still holds for it, so that it can return with the one it has now.
    detached_chats: HashMap<CardId, crate::chat::Session>,
    /// Exact closed pane identities, retained across reconnects to this registry.
    pub(super) closed: HashSet<CardId>,
    /// Line reveal request IDs already seen by this window (including baseline
    /// reveals saved in the registry before this window connected), so a reveal
    /// is applied at most once per window and never replayed by later windows
    /// or stale updates.
    pub(super) seen_reveals: HashSet<uuid::Uuid>,
    /// Unapplied reveal requests queued for editor panes not yet attached.
    pub(super) pending_reveals: HashMap<CardId, PendingReveal>,
    #[cfg(test)]
    local_projection_count: std::cell::Cell<usize>,
    #[cfg(test)]
    pub(super) topology_build_count: std::cell::Cell<usize>,
    /// Structural passes, complete or over a repository's scopes.
    #[cfg(test)]
    pub(super) structural_pass_count: std::cell::Cell<usize>,
    #[cfg(test)]
    view_projection_count: std::cell::Cell<usize>,
    #[cfg(test)]
    selected_projection_count: std::cell::Cell<usize>,
    #[cfg(test)]
    scope_discovery_count: std::cell::Cell<usize>,
    #[cfg(test)]
    pub(super) notification_attribution_count: std::cell::Cell<usize>,
    #[cfg(test)]
    pane_attachment_count: usize,
    #[cfg(test)]
    pub(super) structural_tail_count: usize,
    #[cfg(test)]
    pub(super) chrome_tail_count: usize,
    #[cfg(test)]
    pub(super) publisher_index_entries: usize,
    #[cfg(test)]
    publisher_scope_comparisons: usize,
    /// Scopes complete publications left settled, publishing nothing.
    #[cfg(test)]
    pub(super) settled_publications: usize,
    /// Settled scopes a transfer reached, published from their baseline.
    #[cfg(test)]
    pub(super) transfer_unsettled: usize,
    #[cfg(test)]
    pub(super) chrome_cards_visited: std::cell::Cell<usize>,
    #[cfg(test)]
    order_rewrites: usize,
    #[cfg(test)]
    held_descriptor_clones: std::cell::Cell<usize>,
    /// The daemon answered this window without a shared model to give.
    pub(super) registry_unavailable: bool,
    /// Changes of this window wait for room on the daemon's disk, a new
    /// terminal's pane among them.
    pub(super) disk_full: bool,
    /// The authenticated successor can observe the committed model, but its
    /// shared writer is not available yet.
    pub(super) reopening: Option<WorkspaceReopening>,
    reopening_chats: HashSet<CardId>,
    /// This window joined the registry and has not yet told it which projects
    /// it has open; the next complete reconciliation does.
    pub(super) unintroduced_projects: bool,
    /// This window offered the registry the project order it arranged
    /// before that order was shared.
    pub(super) project_order_offered: bool,
    /// Project moves this window sent that the registry has not answered.
    /// Until it does, the window shows its own order rather than a read
    /// taken before the move.
    pub(super) project_moves_in_flight: usize,
    /// The order a read held back while a move was in flight brought, and
    /// that read's sequence.
    pub(super) deferred_project_order: Option<(u64, Vec<std::path::PathBuf>)>,
    baseline: settlement::ScopeMap<Vec<Pane>>,
    initialized: settlement::ScopeSet,
    seeding: HashSet<Scope>,
    pub(super) seed_attempts: HashMap<Scope, uuid::Uuid>,
    /// Settled seeds whose local differences still need their first publication.
    deferred_seed_publications: HashSet<Scope>,
    /// Layout changes that must wait for this seed's alias adoption.
    seeded_alias_layouts: HashMap<Scope, SeededAliasLayout>,
    /// Definitive failures stay held until an explicit retry or a new registry.
    pub(super) seed_failures: HashMap<Scope, String>,
    /// Subset of `seed_failures` caused by transient transport/connection outages
    /// (e.g., daemon swap) that should retry automatically upon reconnect.
    pub(super) transient_seed_failures: HashSet<Scope>,
    pub(super) pending: Vec<(uuid::Uuid, Scope, Change)>,
    /// Immutable logical-source identity captured when each Update is queued.
    /// A later watcher snapshot must not redefine the origin of a stale edit.
    source_bases: HashMap<uuid::Uuid, (uuid::Uuid, PathBuf)>,
    /// Explicit moves wait for host acceptance before changing local membership.
    pub(in crate::app) requested_transfers: HashMap<uuid::Uuid, RequestedTransfer>,
    /// Acknowledged moves whose outstanding edits still need the writable owner.
    deferred_transfer_updates: HashSet<CardId>,
    /// Old-scope receipts that cannot settle a retry against the destination.
    deferred_transfer_receipts: HashSet<uuid::Uuid>,
    peer_presentation: HashMap<uuid::Uuid, PeerPresentation>,
    deferred_view_conflicts: Vec<DeferredViewConflict>,
    pub attached: Revisioned<HashSet<CardId>>,
    /// Ended terminals a restored window counts as shared until the registry
    /// answers. An ended terminal has nothing to restore, so it is only
    /// released: once no view lists it, it stops counting as shared. Held as
    /// shared, its Close would be refused on every press, waiting for a
    /// registry pane that never comes, as a sign-in's or any shell's opened
    /// outside a project does. Empty once each has been settled, so the
    /// release pass costs nothing after startup.
    pub(super) held_ended: HashSet<CardId>,
    /// Chats a restored window counts as shared until the registry answers.
    /// Each shows only its saved draft until a view admits it, so one that
    /// no view lists, such as a conversation opened outside a project, would
    /// say forever that it reopens once cagents reconnects to its workspace
    /// (#7682). Once no view lists it, it restores the way an unshared
    /// window restores it. Empty once each has been settled.
    pub(super) held_chats: HashSet<CardId>,
    /// New terminals whose Insert has been published, until the view accepts
    /// or drops them. Until then a view that does not list one has not yet
    /// been asked to.
    sent_creations: HashSet<CardId>,
    /// New terminals whose Insert the publisher couldn't queue. Every edge
    /// reconciles while one is listed, so its Insert goes out as soon as it
    /// can, rather than waiting for an edge that changes something.
    unqueued_creations: HashSet<CardId>,
    /// New terminals whose Insert the registry refused, with its reason. Each
    /// keeps its pane, showing that reason, until it is retried or closed;
    /// nothing publishes it or closes it for being absent meanwhile.
    pub(super) refused_creations: Revisioned<HashMap<CardId, String>>,
    retained: Revisioned<HashSet<CardId>>,
    retained_editor_changes: HashMap<CardId, RetainedEditorChange>,
    held_editor_placements: HashSet<CardId>,
    /// Exact chat identity retired by an authoritative view, never inferred from EOF.
    pub closed_chats: HashMap<CardId, crate::chat::Session>,
    /// Last actual canonical descriptors, before optimistic local edits.
    observed_chats: HashMap<CardId, crate::chat::Session>,
    observed_terminals: HashMap<CardId, TerminalSession>,
    pub(super) applying: bool,
    /// Panes `detach_shared_pane` detached that are still in the strip. The
    /// active strip's projection takes them out in its one edit, and
    /// `finish_shared_viewport_projection` takes out any left.
    strip_detached: HashSet<CardId>,
    pub creating_default: Option<TerminalStartIntent>,
    /// An automatic empty pane waiting for this scope's shared panes, bound
    /// to the scope and directory that asked so navigating elsewhere cannot
    /// replay it into another channel.
    pub deferred_default: Option<DeferredDefaultPane>,
    pub defaults: Revisioned<HashMap<CardId, TerminalStartIntent>>,
    default_requests: HashSet<CardId>,
    /// Saved channels waiting for their project or their registry row.
    pub(super) awaiting_saved_checkouts: HashMap<Scope, SavedCheckoutWait>,
    /// Saved channels held locally until checkout publication can be
    /// retried, with why each was refused.
    pub(super) refused_saved_checkouts: HashMap<Scope, CheckoutRefusal>,
    /// Saved channels whose explicit Retry sharing attempt failed.
    pub(super) saved_checkout_retry_failures: HashSet<Scope>,
    /// Scopes waiting for channel publication or canonical pane adoption.
    pub blocked: HashSet<Scope>,
    /// What each scope waiting for canonical pane adoption waits on.
    pub(super) blockers: HashMap<Scope, ScopeBlocker>,
    /// Cards fenced from shared projection and publication, keeping their
    /// local presentation and saved evidence: managed panes that fail their
    /// registry proof, and the local aliases of those panes.
    pub quarantined: HashSet<CardId>,
    /// Fenced and unstarted panes whose close has yet to enter the publisher.
    pub(super) detached_closes: HashMap<CardId, PendingPaneClose>,
    /// Worktree closes that can be published again using their original source.
    worktree_close_retries: HashMap<CardId, PendingPaneClose>,
    /// Worktree chat closes refused before the chat had stopped, with why.
    /// Each is sent once more when it has, and none while it still runs.
    worktree_closes_after_stop: HashMap<CardId, (PendingPaneClose, String)>,
    pub adoptions: Vec<crate::persistence::TerminalPaneAdoption>,
    /// Names this window's own panes had, for the shared panes that took their
    /// place, until they can be published.
    carried_names: Vec<reconcile::CarriedName>,
    /// Chat cards whose shared view re-pointed them since this window last
    /// saved, which its own store must be told explicitly.
    pub chat_adoptions: HashMap<CardId, crate::session::ChatIdentityAdoption>,
    /// Closed chat or terminal cards that something new reopened as a chat
    /// since this window last saved, whose close its own store must be told
    /// to let go.
    pub chat_returns: HashSet<CardId>,
    pub restorations: Vec<crate::persistence::TerminalPaneRestoration>,
    restoration_requests: HashMap<CardId, TerminalId>,
    /// A committed source-scoped retirement that still held this terminal.
    pub(super) terminal_retirements: HashMap<CardId, TerminalRetirement>,
    /// What complete saves keep of scope discovery between passes.
    discovery: discovery::ViewDiscovery,
    startup_scopes: std::cell::RefCell<Option<discovery::StartupScopes>>,
    /// Where each scope's view is in the model, kept between publications.
    view_index: view_index::ViewIndex,
    projection_view_facts: projection_view_facts::ProjectionViewFacts,
    settled_publication: Option<settled_publication::Inputs>,
}

#[derive(Clone, Debug)]
struct SeededAliasLayout {
    aliases: HashSet<CardId>,
    changes: Vec<Change>,
}

impl SeededAliasLayout {
    fn defers(&self, change: &Change) -> bool {
        // Moves and insertions share an order, even when the alias is only
        // one of their anchors.
        matches!(change, Change::Move { .. } | Change::Insert { .. })
            || matches!(change, Change::Update { pane, .. } if self.aliases.contains(&pane.id))
    }

    fn canonical_change(
        &self,
        change: &Change,
        view: &View,
        adoptions: Option<&HashMap<CardId, CardId>>,
    ) -> Option<Change> {
        let canonical_id = |id| {
            if self.aliases.contains(&id) {
                adoptions?.get(&id).copied()
            } else {
                Some(id)
            }
        };
        let pane = |id| {
            let id = canonical_id(id)?;
            view.panes.iter().find(|pane| pane.id == id)
        };
        match change {
            Change::Insert { pane, before } if !self.aliases.contains(&pane.id) => {
                Some(Change::Insert {
                    pane: pane.clone(),
                    // An independent creation still gets its ordinary
                    // append fallback if its proposed anchor cannot adopt.
                    before: before.map(|id| canonical_id(id).unwrap_or(id)),
                })
            }
            Change::InsertIfEmpty { .. } => Some(change.clone()),
            Change::Move { id, before } => Some(Change::Move {
                id: pane(*id)?.id,
                before: match before {
                    Some(anchor) if self.aliases.contains(anchor) => Some(pane(*anchor)?.id),
                    _ => *before,
                },
            }),
            Change::Update {
                before,
                pane: edited,
            } => {
                let canonical = pane(edited.id)?.clone();
                let mut updated = canonical.clone();
                if before.user_title != edited.user_title {
                    updated.user_title = edited.user_title.clone();
                    updated.title = edited.title.clone();
                }
                if before.width_fraction != edited.width_fraction {
                    updated.width_fraction = edited.width_fraction;
                }
                (updated != canonical).then_some(Change::Update {
                    before: canonical,
                    pane: updated,
                })
            }
            _ => None,
        }
    }
}

#[derive(Clone, Debug)]
struct DeferredViewConflict {
    scope: Scope,
    operation: uuid::Uuid,
    change: Change,
    error: String,
    follows_transfer: bool,
}

impl State {
    /// Whether an editor stays in this window only for its unsaved work, where
    /// another window put something else in its pane by now, or closed it.
    pub(super) fn holds_editor(&self, card: CardId) -> bool {
        self.held_editor_placements.contains(&card)
            || self
                .retained_editor_changes
                .get(&card)
                .is_some_and(|change| match change.source {
                    RetainedEditorChangeSource::Replacement(_) => true,
                    // One that was never shared is this window's own.
                    RetainedEditorChangeSource::Removal { retired } => retired,
                })
    }

    /// Whether this window takes `pane` to be in the registry's view of `scope`.
    #[cfg(test)]
    pub(super) fn holds_as_shared(&self, scope: &Scope, pane: CardId) -> bool {
        self.baseline
            .get(scope)
            .is_some_and(|panes| panes.iter().any(|held| held.id == pane))
    }

    /// Holds saved channel `scope` in this window, for `refusal`, which
    /// decides how the channel explains itself.
    pub(super) fn refuse_saved_checkout(
        &mut self,
        scope: Scope,
        retry: bool,
        refusal: CheckoutRefusal,
    ) {
        if retry {
            self.saved_checkout_retry_failures.insert(scope.clone());
        }
        self.refused_saved_checkouts.insert(scope, refusal);
    }

    pub(super) fn reset_blocked_scopes(&mut self) {
        self.blocked.clear();
        self.blockers.clear();
        self.blocked.extend(
            self.refused_saved_checkouts
                .keys()
                .chain(self.awaiting_saved_checkouts.keys())
                .cloned(),
        );
    }

    /// Holds `scope` back until `blocker` no longer does. A pane is kept over
    /// a view as what to name, since a person can do something about it.
    fn block_scope(&mut self, scope: Scope, blocker: ScopeBlocker) {
        if matches!(blocker, ScopeBlocker::Pane { .. }) || !self.blockers.contains_key(&scope) {
            self.blockers.insert(scope.clone(), blocker);
        }
        self.blocked.insert(scope);
    }

    /// Whether an empty local strip means `scope` is empty rather than not
    /// yet loaded: its shared panes have been admitted, or a refusal means
    /// this window keeps the scope's panes locally.
    pub(super) fn scope_settled(&self, scope: &Scope) -> bool {
        self.refused_saved_checkouts.contains_key(scope)
            || self.seed_failures.contains_key(scope)
            || (self.initialized.contains(scope)
                && !self.seeding.contains(scope)
                && !self.blocked.contains(scope))
    }

    /// Whether the store must be told something about a chat card before it
    /// takes the snapshot that shows it.
    pub(super) fn chats_need_recording(&self) -> bool {
        !self.chat_adoptions.is_empty() || !self.chat_returns.is_empty()
    }

    /// What a reconciliation decides for this window's views, as text that
    /// reads the same whatever order its sets iterate in.
    #[cfg(test)]
    pub(super) fn reconciled_view(&self) -> String {
        use super::projection_oracle::sorted_entries;
        let set = |items: &mut dyn Iterator<Item = String>| {
            let mut items = items.collect::<Vec<_>>();
            items.sort_unstable();
            items.join(", ")
        };
        format!(
            "pending: {:?}\nblocked: {}\nquarantined: {}\nclosed: {}\nattached: {}\n\
             sent creations: {}\nunqueued creations: {}\nrefused creations: {}\nretained: {}\nseeding: {}\nseed attempts: {}\nseed failures: {}\n\
             requested transfers: {}\ndefaults: {}\nstrip detached: {}\n\
             closed chats: {}\nobserved chats: {}\nobserved terminals: {}\n\
             adoptions: {:?}\nchat adoptions: {}\nchat returns: {}\nrestorations: {:?}\n\
             restoration requests: {}\ndeferred default: {:?}\ndetached closes: {}\n\
             seen reveals: {}\npending reveals: {}",
            self.pending,
            set(&mut self.blocked.iter().map(|scope| format!("{scope:?}"))),
            set(&mut self.quarantined.iter().map(|id| format!("{id:?}"))),
            set(&mut self.closed.iter().map(|id| format!("{id:?}"))),
            set(&mut self.attached.iter().map(|id| format!("{id:?}"))),
            set(&mut self.sent_creations.iter().map(|id| format!("{id:?}"))),
            set(&mut self.unqueued_creations.iter().map(|id| format!("{id:?}"))),
            sorted_entries(&self.refused_creations),
            set(&mut self.retained.iter().map(|id| format!("{id:?}"))),
            set(&mut self.seeding.iter().map(|scope| format!("{scope:?}"))),
            set(&mut self.seed_attempts.keys().map(|scope| format!("{scope:?}"))),
            sorted_entries(&self.seed_failures),
            sorted_entries(&self.requested_transfers),
            set(&mut self.defaults.keys().map(|id| format!("{id:?}"))),
            set(&mut self.strip_detached.iter().map(|id| format!("{id:?}"))),
            sorted_entries(&self.closed_chats),
            sorted_entries(&self.observed_chats),
            sorted_entries(&self.observed_terminals),
            self.adoptions,
            sorted_entries(&self.chat_adoptions),
            set(&mut self.chat_returns.iter().map(|id| format!("{id:?}"))),
            self.restorations,
            sorted_entries(&self.restoration_requests),
            self.deferred_default,
            set(&mut self.detached_closes.keys().map(|id| format!("{id:?}"))),
            set(&mut self.seen_reveals.iter().map(|id| format!("{id:?}"))),
            sorted_entries(&self.pending_reveals),
        )
    }

    /// Whether the registry has yet to answer this window's offer of `scope`.
    pub(super) fn is_seeding(&self, scope: &Scope) -> bool {
        self.seeding.contains(scope)
    }

    #[cfg(test)]
    pub(super) fn seeding_scopes(&self) -> Vec<Scope> {
        self.seeding.iter().cloned().collect()
    }

    /// Stops comparing each complete pass with a rediscovery, for timing
    /// workloads that measure what a pass costs.
    #[cfg(all(test, feature = "measurements"))]
    pub(super) fn skip_rediscovery_check(&mut self) {
        self.discovery.unchecked = true;
    }

    /// Treats `scope` as already seeded with `panes`, as an acknowledged seed
    /// leaves it.
    #[cfg(test)]
    pub(super) fn initialize(&mut self, scope: Scope, panes: Vec<Pane>) {
        self.baseline.insert(scope.clone(), panes);
        self.initialized.insert(scope);
    }

    /// View edits published and not yet acknowledged, oldest first.
    #[cfg(test)]
    pub(super) fn pending_changes(&self) -> impl DoubleEndedIterator<Item = (&Scope, &Change)> {
        self.pending
            .iter()
            .map(|(_, scope, change)| (scope, change))
    }

    pub(super) fn has_observed_chat(&self, card: CardId) -> bool {
        self.observed_chats.contains_key(&card)
    }

    /// Whether an edit to `card`'s pane is waiting for the registry.
    pub(super) fn has_pending_update(&self, card: CardId) -> bool {
        self.pending
            .iter()
            .any(|(_, _, change)| matches!(change, Change::Update { pane, .. } | Change::UpdateTerminalSource { pane, .. } if pane.id == card))
    }

    pub(super) fn requested_transfer_card(&self, operation: uuid::Uuid) -> Option<CardId> {
        self.requested_transfers
            .get(&operation)
            .map(|transfer| transfer.card)
    }

    pub(super) fn is_requested_transfer(&self, operation: uuid::Uuid) -> bool {
        self.requested_transfers.contains_key(&operation)
    }

    /// Retire exactly the refused intent; unrelated in-flight edits still
    /// project over the authoritative view until their own acknowledgments.
    /// Returns the pane whose pending transfer was cleared, if any.
    pub(super) fn refused(&mut self, operation: uuid::Uuid) -> Option<CardId> {
        let transfer = self
            .requested_transfers
            .remove(&operation)
            .map(|transfer| transfer.card);
        self.peer_presentation.remove(&operation);
        self.source_bases.remove(&operation);
        self.pending.retain(|(id, _, _)| *id != operation);
        transfer
    }

    pub(super) fn prune_restoration_requests(&mut self, workspace: &WorkspaceState) {
        if self.restoration_requests.is_empty() {
            return;
        }
        let open = workspace
            .cards
            .iter()
            .filter_map(|card| {
                if card.existence.is_open()
                    && let CardKind::Terminal(session) = &card.kind
                {
                    return Some((card.id, session.id));
                }
                None
            })
            .collect::<HashMap<_, _>>();
        self.restoration_requests
            .retain(|card, terminal| open.get(card) == Some(terminal));
    }

    /// Forgets sent and refused Inserts for creations no longer pending.
    pub(super) fn forget_settled_creations(&mut self, pending: &HashSet<CardId>) {
        self.sent_creations.retain(|id| pending.contains(id));
        self.unqueued_creations.retain(|id| pending.contains(id));
        if self
            .refused_creations
            .keys()
            .any(|id| !pending.contains(id))
        {
            self.refused_creations.retain(|id, _| pending.contains(id));
        }
    }

    /// A copy of everything a publication reads or writes, so a test can
    /// publish the same state two ways. The copy keeps no discovery or view
    /// index, and its key sets are new sets.
    #[cfg(test)]
    pub(super) fn publication_copy(&self) -> Self {
        let Self {
            automation_interaction,
            removals,
            snapshot_sequence,
            reconciled_topology: _,
            terminal_source_workers,
            scope_absences,
            view_sequences,
            metadata_revisions,
            automation_agent_floor,
            withdrawn_automation_agents,
            detached_chats,
            closed,
            seen_reveals,
            pending_reveals,
            local_projection_count: _,
            topology_build_count: _,
            structural_pass_count: _,
            view_projection_count: _,
            selected_projection_count: _,
            scope_discovery_count: _,
            notification_attribution_count: _,
            pane_attachment_count: _,
            structural_tail_count: _,
            chrome_tail_count: _,
            publisher_index_entries: _,
            publisher_scope_comparisons: _,
            settled_publications: _,
            transfer_unsettled: _,
            chrome_cards_visited: _,
            order_rewrites: _,
            held_descriptor_clones: _,
            registry_unavailable,
            disk_full,
            reopening,
            reopening_chats,
            unintroduced_projects,
            project_order_offered,
            project_moves_in_flight,
            deferred_project_order,
            baseline,
            initialized,
            seeding,
            seed_attempts,
            deferred_seed_publications,
            seeded_alias_layouts,
            seed_failures,
            transient_seed_failures,
            pending,
            source_bases,
            requested_transfers,
            moves_awaiting_channel,
            deferred_transfer_updates,
            deferred_transfer_receipts,
            peer_presentation,
            deferred_view_conflicts,
            attached,
            held_ended,
            held_chats,
            sent_creations,
            unqueued_creations,
            refused_creations,
            retained,
            retained_editor_changes,
            held_editor_placements,
            closed_chats,
            observed_chats,
            observed_terminals,
            applying,
            strip_detached,
            creating_default,
            deferred_default,
            defaults,
            default_requests,
            awaiting_saved_checkouts,
            refused_saved_checkouts,
            saved_checkout_retry_failures,
            blocked,
            blockers,
            quarantined,
            detached_closes,
            worktree_close_retries,
            worktree_closes_after_stop,
            adoptions,
            carried_names,
            chat_adoptions,
            chat_returns,
            restorations,
            restoration_requests,
            terminal_retirements,
            discovery: _,
            startup_scopes: _,
            view_index: _,
            projection_view_facts: _,
            settled_publication: _,
        } = self;
        Self {
            automation_interaction: automation_interaction.clone(),
            removals: removals.clone(),
            snapshot_sequence: *snapshot_sequence,
            terminal_source_workers: terminal_source_workers.clone(),
            scope_absences: scope_absences.clone(),
            view_sequences: view_sequences.clone(),
            metadata_revisions: metadata_revisions.clone(),
            automation_agent_floor: *automation_agent_floor,
            withdrawn_automation_agents: withdrawn_automation_agents.clone(),
            detached_chats: detached_chats.clone(),
            closed: closed.clone(),
            seen_reveals: seen_reveals.clone(),
            pending_reveals: pending_reveals.clone(),
            registry_unavailable: *registry_unavailable,
            disk_full: *disk_full,
            reopening: reopening.clone(),
            reopening_chats: reopening_chats.clone(),
            unintroduced_projects: *unintroduced_projects,
            project_order_offered: *project_order_offered,
            project_moves_in_flight: *project_moves_in_flight,
            deferred_project_order: deferred_project_order.clone(),
            baseline: baseline.clone(),
            initialized: initialized.clone(),
            seeding: seeding.clone(),
            seed_attempts: seed_attempts.clone(),
            deferred_seed_publications: deferred_seed_publications.clone(),
            seeded_alias_layouts: seeded_alias_layouts.clone(),
            seed_failures: seed_failures.clone(),
            transient_seed_failures: transient_seed_failures.clone(),
            pending: pending.clone(),
            source_bases: source_bases.clone(),
            requested_transfers: requested_transfers.clone(),
            moves_awaiting_channel: moves_awaiting_channel.clone(),
            deferred_transfer_updates: deferred_transfer_updates.clone(),
            deferred_transfer_receipts: deferred_transfer_receipts.clone(),
            peer_presentation: peer_presentation.clone(),
            deferred_view_conflicts: deferred_view_conflicts.clone(),
            attached: attached.clone(),
            held_ended: held_ended.clone(),
            held_chats: held_chats.clone(),
            sent_creations: sent_creations.clone(),
            unqueued_creations: unqueued_creations.clone(),
            refused_creations: refused_creations.clone(),
            retained: retained.clone(),
            retained_editor_changes: retained_editor_changes.clone(),
            held_editor_placements: held_editor_placements.clone(),
            closed_chats: closed_chats.clone(),
            observed_chats: observed_chats.clone(),
            observed_terminals: observed_terminals.clone(),
            applying: *applying,
            strip_detached: strip_detached.clone(),
            creating_default: *creating_default,
            deferred_default: deferred_default.clone(),
            defaults: defaults.clone(),
            default_requests: default_requests.clone(),
            awaiting_saved_checkouts: awaiting_saved_checkouts.clone(),
            refused_saved_checkouts: refused_saved_checkouts.clone(),
            saved_checkout_retry_failures: saved_checkout_retry_failures.clone(),
            blocked: blocked.clone(),
            blockers: blockers.clone(),
            quarantined: quarantined.clone(),
            detached_closes: detached_closes.clone(),
            worktree_close_retries: worktree_close_retries.clone(),
            worktree_closes_after_stop: worktree_closes_after_stop.clone(),
            adoptions: adoptions.clone(),
            carried_names: carried_names.clone(),
            chat_adoptions: chat_adoptions.clone(),
            chat_returns: chat_returns.clone(),
            restorations: restorations.clone(),
            restoration_requests: restoration_requests.clone(),
            terminal_retirements: terminal_retirements.clone(),
            ..Self::default()
        }
    }

    pub(super) fn for_workspace(workspace: &WorkspaceState) -> Self {
        // A channel's order lists this window's utility panes among its shared
        // ones, but no view ever holds one: counted as shared, it could never
        // be closed.
        let utility: HashSet<CardId> = workspace
            .cards
            .iter()
            .filter(|card| card.kind.is_utility())
            .map(|card| card.id)
            .collect();
        let attached: HashSet<CardId> = workspace
            .channels
            .iter()
            .filter(|scope| scope.shared)
            .flat_map(|scope| scope.cards.iter().copied())
            .filter(|card| !utility.contains(card))
            .chain(
                workspace
                    .cards
                    .iter()
                    .filter(|card| {
                        workspace.workspace_model_identity.is_some()
                            && card.existence.is_open()
                            && matches!(card.kind, CardKind::Terminal(_) | CardKind::Chat(_))
                    })
                    .map(|card| card.id),
            )
            .collect();
        let held_ended = workspace
            .cards
            .iter()
            .filter(|card| attached.contains(&card.id) && open_ended_terminal(card))
            .map(|card| card.id)
            .collect();
        // As restore holds them: a kept local copy waits for nothing.
        let held_chats = workspace
            .cards
            .iter()
            .filter(|card| {
                attached.contains(&card.id)
                    && card.existence.is_open()
                    && matches!(card.kind, CardKind::Chat(_))
                    && !workspace.local_only_cards.contains(&card.id)
            })
            .map(|card| card.id)
            .collect();
        let seen_reveals: HashSet<uuid::Uuid> = workspace
            .cards
            .iter()
            .filter_map(|card| match &card.kind {
                CardKind::Repository(view) => view.reveal.map(|reveal| reveal.request),
                _ => None,
            })
            .collect();
        Self {
            retained: workspace.local_only_cards.clone().into(),
            detached_closes: workspace.pending_pane_closes.clone(),
            attached: attached.into(),
            held_ended,
            held_chats,
            seen_reveals,
            ..Self::default()
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AliasResolution {
    /// Retire the alias; the view's pane takes its place.
    Adopt,
    /// Retire the alias after moving its unsent draft to the view's pane.
    MoveDraft,
    /// A kept draft copy stays beside the view's pane, holding nothing back.
    Keep,
    /// The alias stays as it is, alone; the rest of its view goes on.
    Fence,
    /// The alias still runs or changes, so its whole view waits for it.
    Block,
}

// A layout snapshot can predate a runtime exit. Missing recipe metadata cannot
// revoke a settled exit for that exact terminal; new identities and live host
// proofs still adopt normally, as do the incoming launch and other metadata.
/// `attached` holds a complete live proof for the terminal `shared` records as
/// still running. An ended record is newer than any attachment made to it.
fn attached_to_same_terminal(attached: &CardKind, shared: &CardKind) -> bool {
    matches!(
        (attached, shared),
        (CardKind::Terminal(attached), CardKind::Terminal(shared))
            if attached.id == shared.id
                && shared.continuity.live_proof().is_some()
                && matches!(attached.continuity, TerminalContinuity::Live { .. })
                && attached
                    .continuity
                    .live_proof()
                    .is_some_and(|proof| proof.is_complete())
    )
}

/// Whether a card's surface is attached, now, under the proof its record
/// claims. A start returns once attached and hibernating keeps the connection,
/// so no current attachment means that connection ended, and the proof may be
/// older than the registry's.
fn surface_attached_under(runtime: Option<&CardRuntime>, kind: &CardKind) -> bool {
    let (Some(CardRuntime::Terminal(surface)), CardKind::Terminal(session)) = (runtime, kind)
    else {
        return false;
    };
    matches!(surface.current_attachment(), Ok(Some(attached))
        if session.continuity.live_proof().as_ref() == Some(&attached))
}

/// Carries the exit this window saw, `observed` from
/// [`Cagents::ended_terminal`], into a shared descriptor that does not have
/// one yet.
fn preserve_observed_terminal_exit(observed: Option<&TerminalSession>, incoming: &mut CardKind) {
    let Some(observed) = observed else {
        return;
    };
    let CardKind::Terminal(incoming) = incoming else {
        return;
    };
    if observed.id != incoming.id {
        return;
    }
    match (&observed.continuity, &mut incoming.continuity) {
        (
            TerminalContinuity::RelaunchAvailable {
                last_exit: Some(exit),
                ..
            }
            | TerminalContinuity::Exited { last_exit: exit },
            TerminalContinuity::RelaunchAvailable { last_exit, .. },
        ) if last_exit.is_none() => *last_exit = Some(exit.clone()),
        _ => {}
    }
}

fn attention_resource(kind: &CardKind) -> Option<(u8, TerminalId)> {
    match kind {
        CardKind::Chat(session) => Some((0, session.id)),
        CardKind::Terminal(session) => Some((1, session.id)),
        _ => None,
    }
}

/// Volatile alias unread requires the same observed conversation/source.
/// Persisted journal notices use a separate, stable logical Session identity:
/// an unseen notice can still restore generic unread after a native reattach.
/// Neither route supplies current activity/fate or execution/cleanup authority.
fn same_attention_update_source(left: &CardKind, right: &CardKind) -> bool {
    match (left, right) {
        (CardKind::Chat(a), CardKind::Chat(b)) => {
            a.proof.as_ref().is_some_and(HostSessionProof::is_complete)
                && b.proof.as_ref().is_some_and(HostSessionProof::is_complete)
                && a.launch.session_id.as_ref().is_some_and(|session| {
                    !session.is_empty() && b.launch.session_id.as_ref() == Some(session)
                })
                && crate::agent_execution::same_chat_process(a, b)
        }
        (CardKind::Terminal(a), CardKind::Terminal(b)) => {
            a.continuity
                .live_proof()
                .is_some_and(|proof| proof.is_complete())
                && b.continuity
                    .live_proof()
                    .is_some_and(|proof| proof.is_complete())
                && crate::agent_execution::same_terminal_process(a, b)
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests;
